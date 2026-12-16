import { utf8ByteLength } from './parser.ts';
import { DEFAULT_FLOWCHART_LIMITS, resolveClassDefTone } from './flowchart-parser.ts';
import type { ClassDefStyle, FlowchartDirection } from './flowchart-types.ts';
import type { ParsedStateDiagram, StateComposite, StateDiagramVersion, StateKind, StateLimits, StateNode, StateNote, StateNoteSide, StateRegion, StateTransition } from './state-types.ts';

export const DEFAULT_STATE_LIMITS: Readonly<StateLimits> = DEFAULT_FLOWCHART_LIMITS;

const STATE_DIRECTIONS = new Set<FlowchartDirection>(['TD', 'TB', 'BT', 'LR', 'RL']);
const STEREOTYPES = new Set<StateKind>(['choice', 'fork', 'join']);
const IDENT_PATTERN = '[A-Za-z_][A-Za-z0-9_]*(?:-[A-Za-z0-9_]+)*';
const CLASS_NAME_RE = /^[A-Za-z_][A-Za-z0-9_-]*$/;
const IDENT_RE = new RegExp(`^${IDENT_PATTERN}$`);
const ENDPOINT_RE = new RegExp(`^(\\[\\*\\]|${IDENT_PATTERN})((?:::[^{}\\s:]*|:::[A-Za-z_][A-Za-z0-9_-]*)*)$`);

function stripStateComment(line: string, lineNo: number): string {
  let inQuotes = false;
  for (let i = 0; i < line.length; i++) {
    const ch = line[i]!;
    if (ch === '\\' && inQuotes && i + 1 < line.length) {
      i++;
      continue;
    }
    if (ch === '"') {
      inQuotes = !inQuotes;
      continue;
    }
    if (!inQuotes && ch === '%' && line[i + 1] === '%') {
      if (line[i + 2] === '{') {
        throw new Error(`Line ${lineNo}: Init directives are not supported; use YAML front matter for "title".`);
      }
      return line.slice(0, i);
    }
  }
  return line;
}

function unquoteString(raw: string, lineNo: number): string {
  if (raw.length < 2 || raw[0] !== '"' || raw[raw.length - 1] !== '"') {
    throw new Error(`Line ${lineNo}: Expected a quoted string.`);
  }
  let out = '';
  for (let i = 1; i < raw.length - 1; i++) {
    const ch = raw[i]!;
    if (ch === '\\' && i + 1 < raw.length - 1) {
      const next = raw[i + 1]!;
      if (next === '"' || next === '\\') {
        out += next;
        i++;
        continue;
      }
      if (next === 'n') {
        out += '\n';
        i++;
        continue;
      }
    }
    out += ch;
  }
  return out;
}

function unquoteYamlScalar(raw: string): string {
  const s = raw.trim();
  if (s.length >= 2 && s[0] === '"' && s[s.length - 1] === '"') {
    return s.slice(1, -1).replace(/\\"/g, '"').replace(/\\\\/g, '\\');
  }
  if (s.length >= 2 && s[0] === "'" && s[s.length - 1] === "'") {
    return s.slice(1, -1).replace(/''/g, "'");
  }
  return s;
}

function parseFrontMatter(rawLines: string[]): { startIdx: number; title: string | null } {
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
  for (let i = first + 1; i < end; i++) {
    const trimmed = rawLines[i]!.trim();
    if (!trimmed || trimmed.startsWith('#')) continue;
    const colon = trimmed.indexOf(':');
    if (colon <= 0) {
      throw new Error(`Line ${i + 1}: Invalid YAML front matter entry.`);
    }
    const key = trimmed.slice(0, colon).trim();
    const val = trimmed.slice(colon + 1).trim();
    if (key === 'title') {
      if (!val) {
        throw new Error(`Line ${i + 1}: Front matter "title" cannot be empty.`);
      }
      title = unquoteYamlScalar(val);
      continue;
    }
    throw new Error(`Line ${i + 1}: Unsupported front matter field "${key}" (only "title" is supported).`);
  }

  return { startIdx: end + 1, title };
}

function parseStateStyleProps(raw: string, lineNo: number): Record<string, string> {
  const cleaned = raw.trim().replace(/;+\s*$/, '');
  const props: Record<string, string> = {};
  const parts = cleaned.split(/(?<!\\),/);
  for (const part of parts) {
    const trimmed = part.trim();
    if (!trimmed) continue;
    const colon = trimmed.indexOf(':');
    if (colon <= 0) {
      throw new Error(`Line ${lineNo}: Invalid style property "${trimmed}" in classDef (expected "key:value").`);
    }
    const key = trimmed.slice(0, colon).trim().toLowerCase();
    const val = trimmed.slice(colon + 1).trim().replace(/\\,/g, ',');
    if (!key || !val) {
      throw new Error(`Line ${lineNo}: Invalid style property "${trimmed}" in classDef (expected "key:value").`);
    }
    props[key] = val;
  }
  if (Object.keys(props).length === 0) {
    throw new Error(`Line ${lineNo}: Invalid classDef statement. Expected "classDef name prop:value".`);
  }
  return props;
}

function parseClassSuffix(raw: string, owner: string, lineNo: number): string[] {
  if (!raw) return [];
  const classes: string[] = [];
  let rest = raw;
  while (rest.length > 0) {
    if (!rest.startsWith(':::')) {
      throw new Error(`Line ${lineNo}: Expected ":::" before class name on "${owner}".`);
    }
    rest = rest.slice(3);
    const nextIdx = rest.indexOf(':::');
    const token = nextIdx === -1 ? rest : rest.slice(0, nextIdx);
    if (!token || !CLASS_NAME_RE.test(token)) {
      throw new Error(`Line ${lineNo}: Expected a valid class name after ":::" on "${owner}".`);
    }
    classes.push(token);
    rest = nextIdx === -1 ? '' : rest.slice(nextIdx);
  }
  return classes;
}

function parseEndpoint(raw: string, lineNo: number): { id: string; isStar: boolean; classes: string[] } {
  const trimmed = raw.trim();
  const match = trimmed.match(ENDPOINT_RE);
  if (!match) {
    throw new Error(`Line ${lineNo}: Invalid state endpoint "${trimmed}".`);
  }
  const id = match[1]!;
  const suffix = match[2] ?? '';
  if (id === '[*]') {
    if (suffix) {
      throw new Error(`Line ${lineNo}: Cannot attach a class to "[*]".`);
    }
    return { id, isStar: true, classes: [] };
  }
  return { id, isStar: false, classes: parseClassSuffix(suffix, id, lineNo) };
}

function findUnquotedArrow(line: string): number {
  let inQuotes = false;
  for (let i = 0; i < line.length - 2; i++) {
    const ch = line[i]!;
    if (ch === '\\' && inQuotes && i + 1 < line.length) {
      i++;
      continue;
    }
    if (ch === '"') {
      inQuotes = !inQuotes;
      continue;
    }
    if (!inQuotes && ch === '-' && line[i + 1] === '-' && line[i + 2] === '>') {
      return i;
    }
  }
  return -1;
}

function findSingleColon(text: string): number {
  let inQuotes = false;
  for (let i = 0; i < text.length; i++) {
    const ch = text[i]!;
    if (ch === '\\' && inQuotes && i + 1 < text.length) {
      i++;
      continue;
    }
    if (ch === '"') {
      inQuotes = !inQuotes;
      continue;
    }
    if (!inQuotes && ch === ':') {
      if (text[i + 1] === ':' && text[i + 2] === ':') {
        i += 2;
        continue;
      }
      return i;
    }
  }
  return -1;
}

function parseQuotedPrefix(text: string, lineNo: number): { value: string; rest: string } {
  if (!text.startsWith('"')) {
    throw new Error(`Line ${lineNo}: Expected quoted state description.`);
  }
  let escaped = false;
  for (let i = 1; i < text.length; i++) {
    const ch = text[i]!;
    if (escaped) {
      escaped = false;
      continue;
    }
    if (ch === '\\') {
      escaped = true;
      continue;
    }
    if (ch === '"') {
      const value = unquoteString(text.slice(0, i + 1), lineNo);
      return { value, rest: text.slice(i + 1).trim() };
    }
  }
  throw new Error(`Line ${lineNo}: Unclosed quoted state description.`);
}

interface ScopeFrame {
  composite: StateComposite;
  region: StateRegion;
  hasDivider: boolean;
  regionHasContent: boolean;
  openLine: number;
}

interface PendingNote {
  target: string;
  side: StateNoteSide;
  lines: string[];
  parentRegionId: string | null;
  line: number;
}

export function parseStateDiagram(src: string, limits?: Partial<StateLimits>): ParsedStateDiagram {
  if (typeof src !== 'string') {
    throw new Error('Expected state diagram source text.');
  }

  const maxBytes = limits?.maxBytes ?? DEFAULT_STATE_LIMITS.maxBytes;
  const maxLines = limits?.maxLines ?? DEFAULT_STATE_LIMITS.maxLines;
  const maxNodes = limits?.maxNodes ?? DEFAULT_STATE_LIMITS.maxNodes;
  const maxEdges = limits?.maxEdges ?? DEFAULT_STATE_LIMITS.maxEdges;
  const maxSubgraphs = limits?.maxSubgraphs ?? DEFAULT_STATE_LIMITS.maxSubgraphs;
  const maxSubgraphDepth = limits?.maxSubgraphDepth ?? DEFAULT_STATE_LIMITS.maxSubgraphDepth;

  if (utf8ByteLength(src) > maxBytes) {
    throw new Error(`State diagram exceeds the ${maxBytes}-byte size limit.`);
  }

  const normalized = src.replace(/^\uFEFF/, '').replaceAll('\r\n', '\n').replaceAll('\r', '\n');
  const rawLines = normalized.split('\n');
  if (rawLines.length > maxLines) {
    throw new Error(`State diagram exceeds the ${maxLines}-line limit.`);
  }

  const front = parseFrontMatter(rawLines);
  const title = front.title;

  let version: StateDiagramVersion | null = null;
  let direction: FlowchartDirection = 'TB';

  const states = new Map<string, StateNode>();
  const composites = new Map<string, StateComposite>();
  const regionMap = new Map<string, StateRegion>();
  const transitions: StateTransition[] = [];
  const notes: StateNote[] = [];
  const classDefs = new Map<string, ClassDefStyle>();
  const pendingClassStmts: Array<{ ids: string[]; classNames: string[]; line: number }> = [];
  const startNodeByScope = new Map<string, string>();
  const endNodeByScope = new Map<string, string>();

  let orderCounter = 0;
  let synthCounter = 0;
  let totalNodeLike = 0;

  const stack: ScopeFrame[] = [];
  let pendingNote: PendingNote | null = null;

  const currentFrame = (): ScopeFrame | null => (stack.length > 0 ? stack[stack.length - 1]! : null);
  const currentRegionId = (): string | null => currentFrame()?.region.id ?? null;
  const currentScopeKey = (): string => currentRegionId() ?? '$root';

  const markRegionContent = (): void => {
    const frame = currentFrame();
    if (frame) frame.regionHasContent = true;
  };

  const countNodeLike = (lineNo: number): void => {
    totalNodeLike++;
    if (totalNodeLike > maxNodes) {
      throw new Error(`Line ${lineNo}: State diagram exceeds the ${maxNodes}-node limit.`);
    }
  };

  const isRegionDescendant = (regionId: string, ancestorCompositeId: string): boolean => {
    let cur: string | null = regionId;
    while (cur) {
      const reg = regionMap.get(cur);
      if (!reg) break;
      if (reg.compositeId === ancestorCompositeId) return true;
      const comp = composites.get(reg.compositeId);
      cur = comp?.parentRegionId ?? null;
    }
    return false;
  };

  const addClasses = (target: string[], extra: string[]): void => {
    for (const c of extra) {
      if (!target.includes(c)) target.push(c);
    }
  };

  const detachStateFromRegion = (node: StateNode): void => {
    if (!node.parentRegionId) return;
    const prev = regionMap.get(node.parentRegionId);
    if (!prev) return;
    const idx = prev.stateIds.indexOf(node.id);
    if (idx !== -1) prev.stateIds.splice(idx, 1);
  };

  const ensureState = (id: string, declared: boolean, lineNo: number, classes: string[] = []): StateNode | StateComposite => {
    const existingComp = composites.get(id);
    if (existingComp) {
      addClasses(existingComp.classes, classes);
      return existingComp;
    }

    const existing = states.get(id);
    const regionId = currentRegionId();
    if (existing) {
      if (
        regionId !== null &&
        existing.parentRegionId !== regionId &&
        !existing.declared &&
        (existing.parentRegionId === null || isRegionDescendant(regionId, regionMap.get(existing.parentRegionId)!.compositeId))
      ) {
        detachStateFromRegion(existing);
        existing.parentRegionId = regionId;
        regionMap.get(regionId)!.stateIds.push(existing.id);
      }
      if (declared) existing.declared = true;
      addClasses(existing.classes, classes);
      return existing;
    }

    countNodeLike(lineNo);
    const node: StateNode = {
      id,
      title: id,
      hasExplicitTitle: false,
      descriptions: [],
      kind: 'state',
      parentRegionId: regionId,
      declared,
      classes: [...classes],
      order: orderCounter++,
      line: lineNo,
    };
    states.set(id, node);
    if (regionId !== null) {
      regionMap.get(regionId)!.stateIds.push(id);
    }
    return node;
  };

  const ensurePseudoStar = (isStart: boolean, lineNo: number): StateNode => {
    const key = currentScopeKey();
    const map = isStart ? startNodeByScope : endNodeByScope;
    const existingId = map.get(key);
    if (existingId) return states.get(existingId)!;

    countNodeLike(lineNo);
    const id = `$st:${isStart ? 'start' : 'end'}:${synthCounter++}`;
    const regionId = currentRegionId();
    const node: StateNode = {
      id,
      title: '',
      hasExplicitTitle: false,
      descriptions: [],
      kind: isStart ? 'start' : 'end',
      parentRegionId: regionId,
      declared: true,
      classes: [],
      order: orderCounter++,
      line: lineNo,
    };
    states.set(id, node);
    map.set(key, id);
    if (regionId !== null) {
      regionMap.get(regionId)!.stateIds.push(id);
    }
    return node;
  };

  const openComposite = (id: string, explicitTitle: string | null, classes: string[], lineNo: number): void => {
    if (composites.has(id)) {
      throw new Error(`Line ${lineNo}: Composite state "${id}" is already defined.`);
    }
    if (composites.size >= maxSubgraphs) {
      throw new Error(`Line ${lineNo}: State diagram exceeds the ${maxSubgraphs}-composite-state limit.`);
    }
    if (stack.length >= maxSubgraphDepth) {
      throw new Error(`Line ${lineNo}: Composite state nesting exceeds the limit of ${maxSubgraphDepth} levels.`);
    }

    let compTitle = explicitTitle ?? id;
    const compClasses: string[] = [...classes];
    let compOrder = orderCounter++;
    const parentRegionId = currentRegionId();

    const prevState = states.get(id);
    if (prevState) {
      if (prevState.kind !== 'state') {
        throw new Error(`Line ${lineNo}: State "${id}" cannot be both a <<${prevState.kind}>> and a composite state.`);
      }
      if (prevState.descriptions.length > 0) {
        throw new Error(`Line ${lineNo}: State "${id}" cannot have both description lines and a composite body.`);
      }
      if (explicitTitle === null && prevState.hasExplicitTitle) {
        compTitle = prevState.title;
      }
      addClasses(compClasses, prevState.classes);
      compOrder = prevState.order;
      detachStateFromRegion(prevState);
      states.delete(id);
    }

    const firstRegion: StateRegion = {
      id: `$st:region:${synthCounter++}`,
      compositeId: id,
      index: 0,
      direction: null,
      stateIds: [],
      childCompositeIds: [],
      line: lineNo,
    };
    const composite: StateComposite = {
      id,
      title: compTitle,
      parentRegionId,
      direction: null,
      regions: [firstRegion],
      classes: compClasses,
      order: compOrder,
      line: lineNo,
    };
    composites.set(id, composite);
    regionMap.set(firstRegion.id, firstRegion);
    if (parentRegionId !== null) {
      regionMap.get(parentRegionId)!.childCompositeIds.push(id);
    }
    markRegionContent();
    stack.push({
      composite,
      region: firstRegion,
      hasDivider: false,
      regionHasContent: false,
      openLine: lineNo,
    });
  };

  const closeComposite = (lineNo: number): void => {
    const frame = stack.pop();
    if (!frame) {
      throw new Error(`Line ${lineNo}: Unexpected "}" without an open composite state.`);
    }
    if (frame.hasDivider && !frame.regionHasContent) {
      throw new Error(`Line ${lineNo}: Empty concurrency region inside composite state "${frame.composite.id}".`);
    }
  };

  const processStatement = (stmt: string, lineNo: number): void => {
    const trimmed = stmt.trim();
    if (!trimmed) return;

    if (trimmed === '}') {
      closeComposite(lineNo);
      return;
    }

    if (trimmed === '--') {
      const frame = currentFrame();
      if (!frame) {
        throw new Error(`Line ${lineNo}: Concurrency divider "--" is only allowed inside a composite state.`);
      }
      if (!frame.regionHasContent) {
        throw new Error(`Line ${lineNo}: Empty concurrency region inside composite state "${frame.composite.id}".`);
      }
      const nextRegion: StateRegion = {
        id: `$st:region:${synthCounter++}`,
        compositeId: frame.composite.id,
        index: frame.composite.regions.length,
        direction: null,
        stateIds: [],
        childCompositeIds: [],
        line: lineNo,
      };
      frame.composite.regions.push(nextRegion);
      regionMap.set(nextRegion.id, nextRegion);
      frame.region = nextRegion;
      frame.hasDivider = true;
      frame.regionHasContent = false;
      return;
    }

    if (/^end\s+note\s*;?$/i.test(trimmed)) {
      throw new Error(`Line ${lineNo}: Unexpected "end note" outside a note block.`);
    }

    // `direction TB|TD|BT|LR|RL`
    const dirMatch = trimmed.match(/^direction\s+([^\s;]+)\s*;?$/i);
    if (dirMatch) {
      const candidate = dirMatch[1]!.toUpperCase() as FlowchartDirection;
      if (!STATE_DIRECTIONS.has(candidate)) {
        throw new Error(`Line ${lineNo}: Invalid direction "${dirMatch[1]}". Expected TB, TD, BT, LR, or RL.`);
      }
      const frame = currentFrame();
      if (!frame) {
        direction = candidate;
      } else {
        if (!frame.hasDivider && !frame.regionHasContent && frame.composite.direction === null) {
          frame.composite.direction = candidate;
        }
        frame.region.direction = candidate;
      }
      return;
    }
    if (/^direction\b/i.test(trimmed)) {
      throw new Error(`Line ${lineNo}: Invalid direction statement. Expected "direction TB|TD|BT|LR|RL".`);
    }

    // `classDef <names> <props>`
    const classDefMatch = trimmed.match(
      /^classDef\s+([A-Za-z_][A-Za-z0-9_-]*(?:\s*,\s*[A-Za-z_][A-Za-z0-9_-]*)*)\s+(.+)$/
    );
    if (classDefMatch) {
      const names = classDefMatch[1]!.split(',').map((s) => s.trim()).filter(Boolean);
      const props = parseStateStyleProps(classDefMatch[2]!, lineNo);
      for (const name of names) {
        const tone = resolveClassDefTone(name, props);
        classDefs.set(name, { name, props, tone });
      }
      return;
    }
    if (/^classDef\b/.test(trimmed)) {
      throw new Error(`Line ${lineNo}: Invalid classDef statement. Expected "classDef name prop:value".`);
    }

    // `class <ids> <className[,className2]>`
    const classMatch = trimmed.match(
      new RegExp(`^class\\s+(${IDENT_PATTERN}(?:\\s*,\\s*${IDENT_PATTERN})*)\\s+([A-Za-z_][A-Za-z0-9_-]*(?:\\s*,\\s*[A-Za-z_][A-Za-z0-9_-]*)*)\\s*;?$`)
    );
    if (classMatch) {
      const ids = classMatch[1]!.split(',').map((s) => s.trim()).filter(Boolean);
      const classNames = classMatch[2]!.split(',').map((s) => s.trim()).filter(Boolean);
      pendingClassStmts.push({ ids, classNames, line: lineNo });
      return;
    }
    if (/^class\b/.test(trimmed)) {
      throw new Error(`Line ${lineNo}: Invalid class statement. Expected "class stateA,stateB className".`);
    }

    // `note left|right of <id>` (single-line with `:` or multi-line ending with `end note`)
    if (/^note\b/i.test(trimmed)) {
      const sideMatch = trimmed.match(/^note\s+([A-Za-z]+)\s+of\s+(.+)$/i);
      if (!sideMatch) {
        throw new Error(`Line ${lineNo}: Invalid note syntax. Expected "note right of State : text" or a multi-line note ending with "end note".`);
      }
      const rawSide = sideMatch[1]!.toLowerCase();
      if (rawSide !== 'left' && rawSide !== 'right') {
        throw new Error(`Line ${lineNo}: Notes only support "left of" or "right of" (got "${sideMatch[1]}").`);
      }
      const side: StateNoteSide = rawSide;
      const afterOf = sideMatch[2]!.trim();
      const colonIdx = afterOf.indexOf(':');
      if (colonIdx !== -1) {
        const target = afterOf.slice(0, colonIdx).trim();
        const text = afterOf.slice(colonIdx + 1).trim();
        if (target === '[*]') {
          throw new Error(`Line ${lineNo}: A note cannot be attached to "[*]".`);
        }
        if (!IDENT_RE.test(target)) {
          throw new Error(`Line ${lineNo}: Invalid note target state "${target}".`);
        }
        if (!text) {
          throw new Error(`Line ${lineNo}: Note on state "${target}" cannot be empty.`);
        }
        const noteLines = text.split(/\\n|<br\s*\/?>/i).map((s) => s.trim()).filter(Boolean);
        if (noteLines.length === 0) {
          throw new Error(`Line ${lineNo}: Note on state "${target}" cannot be empty.`);
        }
        countNodeLike(lineNo);
        notes.push({
          index: notes.length,
          target,
          targetIsComposite: false,
          side,
          lines: noteLines,
          parentRegionId: currentRegionId(),
          line: lineNo,
        });
        return;
      }

      const target = afterOf.replace(/;+$/, '').trim();
      if (target === '[*]') {
        throw new Error(`Line ${lineNo}: A note cannot be attached to "[*]".`);
      }
      if (!IDENT_RE.test(target)) {
        throw new Error(`Line ${lineNo}: Invalid note target state "${target}".`);
      }
      pendingNote = {
        target,
        side,
        lines: [],
        parentRegionId: currentRegionId(),
        line: lineNo,
      };
      return;
    }

    // `state ...` declarations (quoted alias, composite, stereotype, or bare state)
    if (/^state\s+(?!(-->|:))/i.test(trimmed)) {
      const rest0 = trimmed.replace(/^state\s+/i, '').trim();
      let explicitTitle: string | null = null;
      let rest = rest0;

      if (rest.startsWith('"')) {
        const parsedQ = parseQuotedPrefix(rest, lineNo);
        explicitTitle = parsedQ.value;
        const asMatch = parsedQ.rest.match(/^as\s+(.+)$/i);
        if (!asMatch) {
          throw new Error(`Line ${lineNo}: Expected "as <id>" after quoted state description.`);
        }
        rest = asMatch[1]!.trim();
      }

      // Single-line or opening composite: `... {` or `... { inner }`
      const braceIdx = rest.indexOf('{');
      if (braceIdx !== -1) {
        const headRaw = rest.slice(0, braceIdx).trim();
        const afterBrace = rest.slice(braceIdx + 1).trim();
        const ep = parseEndpoint(headRaw, lineNo);
        if (ep.isStar) {
          throw new Error(`Line ${lineNo}: "[*]" cannot be a composite state.`);
        }
        openComposite(ep.id, explicitTitle, ep.classes, lineNo);
        if (afterBrace) {
          const closeIdx = afterBrace.lastIndexOf('}');
          if (closeIdx !== -1) {
            const inner = afterBrace.slice(0, closeIdx).trim();
            const trailing = afterBrace.slice(closeIdx + 1).trim();
            if (trailing) {
              throw new Error(`Line ${lineNo}: Unexpected trailing text "${trailing}" after "}".`);
            }
            if (inner) processStatement(inner, lineNo);
            closeComposite(lineNo);
          } else {
            processStatement(afterBrace, lineNo);
          }
        }
        return;
      }

      // Stereotype: `state id <<choice|fork|join>>`
      const stereoMatch = rest.match(/^(.+?)\s*<<\s*([A-Za-z_][A-Za-z0-9_-]*)\s*>>\s*;?$/);
      if (stereoMatch) {
        if (explicitTitle !== null) {
          throw new Error(`Line ${lineNo}: Quoted description is not allowed on a <<${stereoMatch[2]}>> state.`);
        }
        const rawKind = stereoMatch[2]!.toLowerCase() as StateKind;
        if (!STEREOTYPES.has(rawKind)) {
          throw new Error(`Line ${lineNo}: Unknown state stereotype "<<${stereoMatch[2]}>>". Expected <<choice>>, <<fork>>, or <<join>>.`);
        }
        const ep = parseEndpoint(stereoMatch[1]!, lineNo);
        if (ep.isStar) {
          throw new Error(`Line ${lineNo}: Cannot apply <<${rawKind}>> to "[*]".`);
        }
        if (composites.has(ep.id)) {
          throw new Error(`Line ${lineNo}: State "${ep.id}" cannot be both a composite state and a <<${rawKind}>>.`);
        }
        const node = ensureState(ep.id, true, lineNo, ep.classes) as StateNode;
        if (node.kind !== 'state' && node.kind !== rawKind) {
          throw new Error(`Line ${lineNo}: State "${ep.id}" is already declared as <<${node.kind}>>.`);
        }
        if (node.descriptions.length > 0 || node.hasExplicitTitle) {
          throw new Error(`Line ${lineNo}: State "${ep.id}" cannot have descriptions and be a <<${rawKind}>>.`);
        }
        node.kind = rawKind;
        node.title = '';
        markRegionContent();
        return;
      }

      // `state "Description" as id` or `state id`
      const cleanRest = rest.replace(/;+$/, '').trim();
      if (!cleanRest) {
        throw new Error(`Line ${lineNo}: Expected a state identifier after "state".`);
      }
      const ep = parseEndpoint(cleanRest, lineNo);
      if (ep.isStar) {
        throw new Error(`Line ${lineNo}: "[*]" cannot be declared with "state".`);
      }
      const existingComp = composites.get(ep.id);
      if (existingComp) {
        if (explicitTitle !== null) existingComp.title = explicitTitle;
        addClasses(existingComp.classes, ep.classes);
        markRegionContent();
        return;
      }
      const node = ensureState(ep.id, true, lineNo, ep.classes) as StateNode;
      if (explicitTitle !== null) {
        if (node.kind !== 'state') {
          throw new Error(`Line ${lineNo}: State "${ep.id}" cannot have a title and be a <<${node.kind}>>.`);
        }
        node.title = explicitTitle;
        node.hasExplicitTitle = true;
      }
      markRegionContent();
      return;
    }

    // Transitions: `A --> B` or `A --> B : label`
    const arrowIdx = findUnquotedArrow(trimmed);
    if (arrowIdx !== -1) {
      const leftRaw = trimmed.slice(0, arrowIdx).trim();
      const rightFull = trimmed.slice(arrowIdx + 3).trim();
      if (!leftRaw || !rightFull) {
        throw new Error(`Line ${lineNo}: Incomplete transition; expected both source and target states around "-->".`);
      }
      const colonIdx = findSingleColon(rightFull);
      let rightRaw = rightFull;
      let label: string | null = null;
      if (colonIdx !== -1) {
        rightRaw = rightFull.slice(0, colonIdx).trim();
        label = rightFull.slice(colonIdx + 1).trim();
        if (!label) {
          throw new Error(`Line ${lineNo}: Expected transition label after ":".`);
        }
      } else {
        rightRaw = rightRaw.replace(/;+$/, '').trim();
      }
      if (!rightRaw) {
        throw new Error(`Line ${lineNo}: Incomplete transition; expected target state after "-->".`);
      }
      if (rightRaw.includes('-->')) {
        throw new Error(`Line ${lineNo}: Chained transitions on one line are not supported; write one "A --> B" per line.`);
      }
      const fromEp = parseEndpoint(leftRaw, lineNo);
      const toEp = parseEndpoint(rightRaw, lineNo);
      if (transitions.length >= maxEdges) {
        throw new Error(`Line ${lineNo}: State diagram exceeds the ${maxEdges}-transition limit.`);
      }
      const fromId = fromEp.isStar ? ensurePseudoStar(true, lineNo).id : ensureState(fromEp.id, false, lineNo, fromEp.classes).id;
      const toId = toEp.isStar ? ensurePseudoStar(false, lineNo).id : ensureState(toEp.id, false, lineNo, toEp.classes).id;
      transitions.push({
        index: transitions.length,
        from: fromId,
        fromIsComposite: false,
        to: toId,
        toIsComposite: false,
        label,
        line: lineNo,
      });
      markRegionContent();
      return;
    }

    // Catch single-dash arrow `->` clearly
    if (/^[A-Za-z_\[\*]/.test(trimmed) && /(?:^|[^-])->(?:[^-]|$)/.test(trimmed)) {
      throw new Error(`Line ${lineNo}: Use "-->" (two dashes) for state transitions, not "->".`);
    }

    // State description: `id : description`
    const descColon = findSingleColon(trimmed);
    if (descColon !== -1) {
      const leftRaw = trimmed.slice(0, descColon).trim();
      const descText = trimmed.slice(descColon + 1).trim();
      const ep = parseEndpoint(leftRaw, lineNo);
      if (ep.isStar) {
        throw new Error(`Line ${lineNo}: "[*]" cannot have a description.`);
      }
      if (!descText) {
        throw new Error(`Line ${lineNo}: Expected state description after ":".`);
      }
      if (composites.has(ep.id)) {
        throw new Error(`Line ${lineNo}: Composite state "${ep.id}" cannot have description lines.`);
      }
      const node = ensureState(ep.id, true, lineNo, ep.classes) as StateNode;
      if (node.kind !== 'state') {
        throw new Error(`Line ${lineNo}: State "${ep.id}" cannot have description lines and be a <<${node.kind}>>.`);
      }
      node.descriptions.push(descText);
      markRegionContent();
      return;
    }

    // Bare state id (with optional `:::className` and optional trailing `;`)
    const bare = trimmed.replace(/;+$/, '').trim();
    if (ENDPOINT_RE.test(bare)) {
      const ep = parseEndpoint(bare, lineNo);
      if (ep.isStar) {
        throw new Error(`Line ${lineNo}: "[*]" must be part of a transition (for example "[*] --> State").`);
      }
      ensureState(ep.id, true, lineNo, ep.classes);
      markRegionContent();
      return;
    }

    throw new Error(`Line ${lineNo}: Unrecognized state diagram statement "${trimmed}".`);
  };

  for (let i = front.startIdx; i < rawLines.length; i++) {
    const lineNo = i + 1;
    const raw = rawLines[i]!;

    if (pendingNote) {
      if (/^\s*end\s+note\s*;?\s*$/i.test(raw)) {
        if (pendingNote.lines.length === 0) {
          throw new Error(`Line ${pendingNote.line}: Note on state "${pendingNote.target}" cannot be empty.`);
        }
        countNodeLike(pendingNote.line);
        notes.push({
          index: notes.length,
          target: pendingNote.target,
          targetIsComposite: false,
          side: pendingNote.side,
          lines: pendingNote.lines,
          parentRegionId: pendingNote.parentRegionId,
          line: pendingNote.line,
        });
        pendingNote = null;
        continue;
      }
      const noteLine = raw.trim();
      if (noteLine && !noteLine.startsWith('%%')) {
        pendingNote.lines.push(noteLine);
      }
      continue;
    }

    const noComment = stripStateComment(raw, lineNo).trim();
    if (!noComment) continue;

    if (version === null) {
      const cleanHeader = noComment.replace(/;+$/, '').trim();
      if (cleanHeader === 'stateDiagram-v2') {
        version = 'v2';
        continue;
      }
      if (cleanHeader === 'stateDiagram') {
        version = 'v1';
        continue;
      }
      throw new Error(`Line ${lineNo}: Expected "stateDiagram-v2" or "stateDiagram" header.`);
    }

    processStatement(noComment, lineNo);
  }

  if (pendingNote) {
    throw new Error(`Line ${pendingNote.line}: Unclosed note on state "${pendingNote.target}" (expected "end note").`);
  }

  if (stack.length > 0) {
    const unclosed = stack[stack.length - 1]!;
    throw new Error(`Line ${unclosed.openLine}: Unclosed composite state "${unclosed.composite.id}" (expected closing "}").`);
  }

  if (version === null) {
    throw new Error(`Line ${front.startIdx + 1}: Expected "stateDiagram-v2" or "stateDiagram" header.`);
  }

  // Apply deferred `class id1,id2 className` statements.
  for (const stmt of pendingClassStmts) {
    for (const id of stmt.ids) {
      const node = states.get(id);
      if (node) {
        addClasses(node.classes, stmt.classNames);
        continue;
      }
      const comp = composites.get(id);
      if (comp) {
        addClasses(comp.classes, stmt.classNames);
        continue;
      }
      throw new Error(`Line ${stmt.line}: Class statement references unknown state "${id}".`);
    }
  }

  // Resolve composite endpoint flags on transitions.
  for (const t of transitions) {
    t.fromIsComposite = composites.has(t.from);
    t.toIsComposite = composites.has(t.to);
  }

  // Validate note targets against declared states and composites.
  for (const n of notes) {
    if (composites.has(n.target)) {
      n.targetIsComposite = true;
    } else if (states.has(n.target)) {
      n.targetIsComposite = false;
    } else {
      throw new Error(`Line ${n.line}: Note references unknown state "${n.target}".`);
    }
  }

  return {
    version,
    direction,
    title,
    states: [...states.values()],
    composites: [...composites.values()],
    transitions,
    notes,
    classDefs,
  };
}
