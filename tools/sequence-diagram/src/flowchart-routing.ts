import { fmt } from './flowchart-shapes.ts';
import type { EdgeRoutingStyle, Point, RectBox } from './flowchart-types.ts';

export interface LayoutBudget {
  used: number;
  readonly limit: number;
}

export function createLayoutBudget(limit: number): LayoutBudget {
  return { used: 0, limit };
}

export function spend(budget: LayoutBudget | undefined, amount = 1): void {
  if (!budget) return;
  budget.used += amount;
  if (budget.used > budget.limit) {
    throw new Error(`This flowchart is too complex to draw (layout budget of ${budget.limit} exceeded).`);
  }
}

export interface RoutingObstacle {
  id: string;
  isSg: boolean;
  box: RectBox;
}

export function segmentIntersectsRect(a: Point, b: Point, r: RectBox, pad = 2): boolean {
  const minX = r.x - pad;
  const maxX = r.x + r.width + pad;
  const minY = r.y - pad;
  const maxY = r.y + r.height + pad;
  if (minX > maxX || minY > maxY) return false;
  const ax = a.x;
  const ay = a.y;
  const bx = b.x;
  const by = b.y;
  if (
    (ax > bx ? ax : bx) < minX ||
    (ax < bx ? ax : bx) > maxX ||
    (ay > by ? ay : by) < minY ||
    (ay < by ? ay : by) > maxY
  ) {
    return false;
  }
  const dx = bx - ax;
  const dy = by - ay;
  let t0 = 0;
  let t1 = 1;
  if (Math.abs(dx) < 1e-9) {
    if (ax < minX || ax > maxX) return false;
  } else {
    const invDx = 1 / dx;
    let r0 = (minX - ax) * invDx;
    let r1 = (maxX - ax) * invDx;
    if (r0 > r1) {
      const tmp = r0;
      r0 = r1;
      r1 = tmp;
    }
    if (r0 > t0) t0 = r0;
    if (r1 < t1) t1 = r1;
    if (t0 > t1) return false;
  }
  if (Math.abs(dy) < 1e-9) {
    if (ay < minY || ay > maxY) return false;
  } else {
    const invDy = 1 / dy;
    let r0 = (minY - ay) * invDy;
    let r1 = (maxY - ay) * invDy;
    if (r0 > r1) {
      const tmp = r0;
      r0 = r1;
      r1 = tmp;
    }
    if (r0 > t0) t0 = r0;
    if (r1 < t1) t1 = r1;
    if (t0 > t1) return false;
  }
  return t0 <= t1;
}

// Strict-interior segment test against a box expanded by `pad` (or shrunk when negative).
function segmentEntersRect(a: Point, b: Point, r: RectBox, pad: number): boolean {
  const minX = r.x - pad;
  const maxX = r.x + r.width + pad;
  const minY = r.y - pad;
  const maxY = r.y + r.height + pad;
  if (minX >= maxX || minY >= maxY) return false;
  const ax = a.x;
  const ay = a.y;
  const bx = b.x;
  const by = b.y;
  if (
    (ax > bx ? ax : bx) <= minX ||
    (ax < bx ? ax : bx) >= maxX ||
    (ay > by ? ay : by) <= minY ||
    (ay < by ? ay : by) >= maxY
  ) {
    return false;
  }
  const dx = bx - ax;
  const dy = by - ay;
  let t0 = 0;
  let t1 = 1;
  if (Math.abs(dx) < 1e-9) {
    if (ax <= minX || ax >= maxX) return false;
  } else {
    const invDx = 1 / dx;
    let r0 = (minX - ax) * invDx;
    let r1 = (maxX - ax) * invDx;
    if (r0 > r1) {
      const tmp = r0;
      r0 = r1;
      r1 = tmp;
    }
    if (r0 > t0) t0 = r0;
    if (r1 < t1) t1 = r1;
    if (t0 >= t1) return false;
  }
  if (Math.abs(dy) < 1e-9) {
    if (ay <= minY || ay >= maxY) return false;
  } else {
    const invDy = 1 / dy;
    let r0 = (minY - ay) * invDy;
    let r1 = (maxY - ay) * invDy;
    if (r0 > r1) {
      const tmp = r0;
      r0 = r1;
      r1 = tmp;
    }
    if (r0 > t0) t0 = r0;
    if (r1 < t1) t1 = r1;
    if (t0 >= t1) return false;
  }
  return t0 < t1;
}

function segmentEntersAny(
  a: Point,
  b: Point,
  obstacles: readonly RoutingObstacle[],
  srcId: string,
  srcIsSg: boolean,
  dstId: string,
  dstIsSg: boolean,
  pad: number,
  budget: LayoutBudget
): boolean {
  const sMinX = a.x < b.x ? a.x : b.x;
  const sMaxX = a.x > b.x ? a.x : b.x;
  const sMinY = a.y < b.y ? a.y : b.y;
  const sMaxY = a.y > b.y ? a.y : b.y;
  for (let i = 0; i < obstacles.length; i++) {
    const obs = obstacles[i]!;
    if ((obs.id === srcId && obs.isSg === srcIsSg) || (obs.id === dstId && obs.isSg === dstIsSg)) {
      continue;
    }
    const r = obs.box;
    if (
      sMaxX <= r.x - pad ||
      sMinX >= r.x + r.width + pad ||
      sMaxY <= r.y - pad ||
      sMinY >= r.y + r.height + pad
    ) {
      continue;
    }
    if (segmentEntersRect(a, b, r, pad)) {
      spend(budget, i + 1);
      return true;
    }
  }
  spend(budget, obstacles.length + 1);
  return false;
}

function polylineEntersAny(
  pts: readonly Point[],
  obstacles: readonly RoutingObstacle[],
  srcId: string,
  srcIsSg: boolean,
  dstId: string,
  dstIsSg: boolean,
  pad: number,
  budget: LayoutBudget
): boolean {
  for (let i = 0; i < pts.length - 1; i++) {
    if (segmentEntersAny(pts[i]!, pts[i + 1]!, obstacles, srcId, srcIsSg, dstId, dstIsSg, pad, budget)) {
      return true;
    }
  }
  return false;
}

// Simplify orthogonal/mixed routes with tight tolerance so long segments cannot drift into obstacles.
function simplifyRoutePoints(pts: readonly Point[]): Point[] {
  const out: Point[] = [];
  for (let i = 0; i < pts.length; i++) {
    const p = pts[i]!;
    const prev = out.at(-1);
    if (prev && Math.abs(p.x - prev.x) < 1e-3 && Math.abs(p.y - prev.y) < 1e-3) {
      continue;
    }
    out.push(p);
    while (out.length >= 3) {
      const a = out[out.length - 3]!;
      const b = out[out.length - 2]!;
      const c = out[out.length - 1]!;
      const sameX = Math.abs(a.x - b.x) < 1e-3 && Math.abs(b.x - c.x) < 1e-3;
      const sameY = Math.abs(a.y - b.y) < 1e-3 && Math.abs(b.y - c.y) < 1e-3;
      if (sameX || sameY) {
        out.splice(out.length - 2, 1);
      } else {
        break;
      }
    }
  }
  return out;
}

function lowerBound(arr: readonly number[], target: number): number {
  let lo = 0;
  let hi = arr.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (arr[mid]! < target) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}

// Build minimal separating channel coordinates using adjacent (right, left) obstacle edge pairs.
// For any two intervals separated by > 0, at least one (R, L) adjacent pair lies strictly between them.
function buildChannelCoords(
  obstacles: readonly RoutingObstacle[],
  seedBoxes: readonly RectBox[],
  isX: boolean,
  pad: number,
  outerMargin: number,
  budget: LayoutBudget
): number[] {
  const raw: Array<{ v: number; m: number }> = [];
  const pushBox = (b: RectBox): void => {
    const a = (isX ? b.x : b.y) - pad;
    const c = (isX ? b.x + b.width : b.y + b.height) + pad;
    raw.push({ v: a, m: 1 }, { v: c, m: 2 });
  };
  for (const obs of obstacles) pushBox(obs.box);
  for (const sb of seedBoxes) pushBox(sb);
  spend(budget, raw.length * 4 + 1);
  if (raw.length === 0) return [0];

  raw.sort((u, v) => u.v - v.v);
  const merged: Array<{ v: number; m: number }> = [];
  for (let i = 0; i < raw.length; i++) {
    const cur = raw[i]!;
    const last = merged.at(-1);
    if (last && cur.v - last.v < 1e-5) {
      last.m |= cur.m;
    } else {
      merged.push({ v: cur.v, m: cur.m });
    }
  }

  const out: number[] = [merged[0]!.v - outerMargin];
  for (let i = 0; i < merged.length - 1; i++) {
    const a = merged[i]!;
    const b = merged[i + 1]!;
    if ((a.m & 2) !== 0 && (b.m & 1) !== 0 && b.v - a.v > 1e-5) {
      out.push((a.v + b.v) / 2);
    }
  }
  out.push(merged.at(-1)!.v + outerMargin);
  spend(budget, merged.length + out.length);
  return out;
}

interface ChannelGrid {
  pad: number;
  xs: number[];
  ys: number[];
  w: number;
  h: number;
  ptFree: Uint8Array;
  hFree: Uint8Array;
  vFree: Uint8Array;
  // Prefix sums of blocked edges along each row/column for O(1) axis-aligned visibility queries.
  hBlockedPref: Int32Array;
  vBlockedPref: Int32Array;
  // Reusable A* buffers (2 states per cell: dir 0 = H, dir 1 = V).
  gScore: Float64Array;
  parent: Int32Array;
  seen: Uint32Array;
  closed: Uint32Array;
  gen: number;
  heapState: Int32Array;
  heapF: Float64Array;
  // Lazily built BFS parent tree toward the obstacle-free outer ring (-1 = unreachable, -2 = on ring).
  escapeParent: Int32Array | null;
  escapeDist: Int32Array | null;
}

function buildChannelGrid(
  obstacles: readonly RoutingObstacle[],
  seedBoxes: readonly RectBox[],
  pad: number,
  budget: LayoutBudget
): ChannelGrid {
  const outerMargin = 28;
  const xs = buildChannelCoords(obstacles, seedBoxes, true, pad, outerMargin, budget);
  const ys = buildChannelCoords(obstacles, seedBoxes, false, pad, outerMargin, budget);
  const w = xs.length;
  const h = ys.length;
  const cells = w * h;
  spend(budget, cells * 2 + obstacles.length * 4 + 1);

  const ptFree = new Uint8Array(cells);
  const hFree = new Uint8Array(cells);
  const vFree = new Uint8Array(cells);
  ptFree.fill(1);
  hFree.fill(1);
  vFree.fill(1);

  for (let i = 0; i < obstacles.length; i++) {
    const r = obstacles[i]!.box;
    const x0 = r.x - pad;
    const x1 = r.x + r.width + pad;
    const y0 = r.y - pad;
    const y1 = r.y + r.height + pad;

    // Grid points strictly inside (x0, x1) x (y0, y1)
    let ixStart = lowerBound(xs, x0);
    while (ixStart < w && xs[ixStart]! <= x0) ixStart++;
    let ixEnd = lowerBound(xs, x1) - 1;
    while (ixEnd >= 0 && xs[ixEnd]! >= x1) ixEnd--;

    let iyStart = lowerBound(ys, y0);
    while (iyStart < h && ys[iyStart]! <= y0) iyStart++;
    let iyEnd = lowerBound(ys, y1) - 1;
    while (iyEnd >= 0 && ys[iyEnd]! >= y1) iyEnd--;

    // Horizontal segments [xs[ix], xs[ix+1]] at y = ys[iy] entering (x0, x1) x (y0, y1)
    let hIxStart = lowerBound(xs, x0) - 1;
    if (hIxStart < 0) hIxStart = 0;
    while (hIxStart < w - 1 && xs[hIxStart + 1]! <= x0) hIxStart++;
    let hIxEnd = lowerBound(xs, x1) - 1;
    if (hIxEnd >= w - 1) hIxEnd = w - 2;
    while (hIxEnd >= 0 && xs[hIxEnd]! >= x1) hIxEnd--;

    // Vertical segments [ys[iy], ys[iy+1]] at x = xs[ix] entering (x0, x1) x (y0, y1)
    let vIyStart = lowerBound(ys, y0) - 1;
    if (vIyStart < 0) vIyStart = 0;
    while (vIyStart < h - 1 && ys[vIyStart + 1]! <= y0) vIyStart++;
    let vIyEnd = lowerBound(ys, y1) - 1;
    if (vIyEnd >= h - 1) vIyEnd = h - 2;
    while (vIyEnd >= 0 && ys[vIyEnd]! >= y1) vIyEnd--;

    let marked = 0;
    for (let iy = iyStart; iy <= iyEnd; iy++) {
      const row = iy * w;
      for (let ix = ixStart; ix <= ixEnd; ix++) ptFree[row + ix] = 0;
      for (let ix = hIxStart; ix <= hIxEnd; ix++) hFree[row + ix] = 0;
      marked += Math.max(0, ixEnd - ixStart + 1) + Math.max(0, hIxEnd - hIxStart + 1);
    }
    for (let iy = vIyStart; iy <= vIyEnd; iy++) {
      const row = iy * w;
      for (let ix = ixStart; ix <= ixEnd; ix++) vFree[row + ix] = 0;
      marked += Math.max(0, ixEnd - ixStart + 1);
    }
    spend(budget, marked + 1);
  }

  const hBlockedPref = new Int32Array(cells);
  for (let iy = 0; iy < h; iy++) {
    const row = iy * w;
    let acc = 0;
    hBlockedPref[row] = 0;
    for (let ix = 0; ix < w - 1; ix++) {
      acc += hFree[row + ix] === 1 ? 0 : 1;
      hBlockedPref[row + ix + 1] = acc;
    }
  }
  const vBlockedPref = new Int32Array(cells);
  for (let ix = 0; ix < w; ix++) {
    let acc = 0;
    vBlockedPref[ix] = 0;
    for (let iy = 0; iy < h - 1; iy++) {
      acc += vFree[iy * w + ix] === 1 ? 0 : 1;
      vBlockedPref[(iy + 1) * w + ix] = acc;
    }
  }

  const states = cells * 2;
  return {
    pad,
    xs,
    ys,
    w,
    h,
    ptFree,
    hFree,
    vFree,
    hBlockedPref,
    vBlockedPref,
    gScore: new Float64Array(states),
    parent: new Int32Array(states),
    seen: new Uint32Array(states),
    closed: new Uint32Array(states),
    gen: 0,
    heapState: new Int32Array(states + 16),
    heapF: new Float64Array(states + 16),
    escapeParent: null,
    escapeDist: null,
  };
}

function isHClear(g: ChannelGrid, ixA: number, ixB: number, iy: number): boolean {
  const row = iy * g.w;
  const lo = ixA < ixB ? ixA : ixB;
  const hi = ixA < ixB ? ixB : ixA;
  return g.hBlockedPref[row + hi] === g.hBlockedPref[row + lo];
}

function isVClear(g: ChannelGrid, iyA: number, iyB: number, ix: number): boolean {
  const lo = iyA < iyB ? iyA : iyB;
  const hi = iyA < iyB ? iyB : iyA;
  return g.vBlockedPref[hi * g.w + ix] === g.vBlockedPref[lo * g.w + ix];
}

function ensureEscapeTree(g: ChannelGrid, budget: LayoutBudget): void {
  if (g.escapeParent !== null) return;
  const { w, h, ptFree, hFree, vFree } = g;
  const cells = w * h;
  const ep = new Int32Array(cells);
  const ed = new Int32Array(cells);
  ep.fill(-1);
  ed.fill(-1);
  const queue = new Int32Array(cells);
  let head = 0;
  let tail = 0;

  const seed = (ix: number, iy: number): void => {
    const idx = iy * w + ix;
    if (ep[idx] !== -1 || ptFree[idx] !== 1) return;
    ep[idx] = -2;
    ed[idx] = 0;
    queue[tail++] = idx;
  };
  for (let ix = 0; ix < w; ix++) {
    seed(ix, 0);
    seed(ix, h - 1);
  }
  for (let iy = 1; iy < h - 1; iy++) {
    seed(0, iy);
    seed(w - 1, iy);
  }

  while (head < tail) {
    const cur = queue[head++]!;
    const d = ed[cur]! + 1;
    const ix = cur % w;
    const iy = (cur - ix) / w;
    if (ix + 1 < w && hFree[cur] === 1 && ep[cur + 1] === -1 && ptFree[cur + 1] === 1) {
      ep[cur + 1] = cur;
      ed[cur + 1] = d;
      queue[tail++] = cur + 1;
    }
    if (ix > 0 && hFree[cur - 1] === 1 && ep[cur - 1] === -1 && ptFree[cur - 1] === 1) {
      ep[cur - 1] = cur;
      ed[cur - 1] = d;
      queue[tail++] = cur - 1;
    }
    if (iy + 1 < h && vFree[cur] === 1 && ep[cur + w] === -1 && ptFree[cur + w] === 1) {
      ep[cur + w] = cur;
      ed[cur + w] = d;
      queue[tail++] = cur + w;
    }
    if (iy > 0 && vFree[cur - w] === 1 && ep[cur - w] === -1 && ptFree[cur - w] === 1) {
      ep[cur - w] = cur;
      ed[cur - w] = d;
      queue[tail++] = cur - w;
    }
  }
  spend(budget, tail * 4 + cells + 1);
  g.escapeParent = ep;
  g.escapeDist = ed;
}

// Face indices: 0 = right (+x), 1 = left (-x), 2 = bottom (+y), 3 = top (-y).
interface GridPort {
  ix: number;
  iy: number;
  dir: 0 | 1; // direction of final segment arriving at (ix, iy): 0 = H, 1 = V
  face: 0 | 1 | 2 | 3;
  stub: Point[]; // ordered from box boundary to (xs[ix], ys[iy])
  penalty: number;
}

const BEND_PENALTY = 120;
const MAX_ASTAR_POPS = 3500;
const MAX_TOTAL_ASTAR_POPS = 450_000;

function facePenalty(face: 0 | 1 | 2 | 3, prefFace: 0 | 1 | 2 | 3, isBack: boolean): number {
  if (isBack) {
    const prefHoriz = prefFace <= 1;
    const faceHoriz = face <= 1;
    if (faceHoriz !== prefHoriz) return 0;
    return face === prefFace ? 80 : 120;
  }
  if (face === prefFace) return 0;
  const opp = prefFace ^ 1;
  if (face === opp) return 240;
  return 90;
}

function collectPorts(
  g: ChannelGrid,
  box: RectBox,
  prefPt: Point,
  prefFace: 0 | 1 | 2 | 3,
  isBack: boolean,
  isSrc: boolean,
  boundaryFn: (isSrc: boolean, face: 0 | 1 | 2 | 3, coord: number) => Point,
  obstacles: readonly RoutingObstacle[],
  srcId: string,
  srcIsSg: boolean,
  dstId: string,
  dstIsSg: boolean,
  allowInward: boolean,
  budget: LayoutBudget
): GridPort[] {
  const { xs, ys, w, h, ptFree, pad } = g;
  const ports: GridPort[] = [];
  const seenKeys = new Set<number>();
  const cx = box.x + box.width / 2;
  const cy = box.y + box.height / 2;
  const stubPad = Math.max(0.25, pad - 0.1);

  const tryAdd = (ix: number, iy: number, dir: 0 | 1, face: 0 | 1 | 2 | 3, stub: Point[], extraPen: number): void => {
    if (ix < 0 || ix >= w || iy < 0 || iy >= h) return;
    if (ptFree[iy * w + ix] !== 1) return;
    const key = ((iy * w + ix) << 3) | (dir << 2) | face;
    if (seenKeys.has(key)) return;
    if (polylineEntersAny(stub, obstacles, srcId, srcIsSg, dstId, dstIsSg, stubPad, budget)) return;
    seenKeys.add(key);
    ports.push({
      ix,
      iy,
      dir,
      face,
      stub,
      penalty: facePenalty(face, prefFace, isBack) + extraPen,
    });
  };

  const ixLeft = lowerBound(xs, box.x - 1e-4) - 1;
  let ixRight = lowerBound(xs, box.x + box.width + 1e-4);
  if (ixRight >= w) ixRight = w - 1;
  const iyTop = lowerBound(ys, box.y - 1e-4) - 1;
  let iyBot = lowerBound(ys, box.y + box.height + 1e-4);
  if (iyBot >= h) iyBot = h - 1;

  // Candidate Y indices inside box (sorted closest to prefPt.y)
  const innerYs: number[] = [];
  const iyInStart = lowerBound(ys, box.y + 1);
  for (let iy = iyInStart; iy < h && ys[iy]! <= box.y + box.height - 1; iy++) {
    innerYs.push(iy);
  }
  innerYs.sort((a, b) => Math.abs(ys[a]! - prefPt.y) - Math.abs(ys[b]! - prefPt.y));

  // Candidate X indices inside box (sorted closest to prefPt.x)
  const innerXs: number[] = [];
  const ixInStart = lowerBound(xs, box.x + 1);
  for (let ix = ixInStart; ix < w && xs[ix]! <= box.x + box.width - 1; ix++) {
    innerXs.push(ix);
  }
  innerXs.sort((a, b) => Math.abs(xs[a]! - prefPt.x) - Math.abs(xs[b]! - prefPt.x));

  const clampY = (y: number): number => {
    const margin = Math.min(6, box.height * 0.25);
    return Math.max(box.y + margin, Math.min(box.y + box.height - margin, y));
  };
  const clampX = (x: number): number => {
    const margin = Math.min(6, box.width * 0.25);
    return Math.max(box.x + margin, Math.min(box.x + box.width - margin, x));
  };

  const prefY = clampY(prefPt.y);
  const prefX = clampX(prefPt.x);

  // Horizontal faces: 0 = right, 1 = left
  for (const face of [0, 1] as const) {
    const ixCandidates: number[] = [];
    const ixOut = face === 0 ? ixRight : ixLeft;
    if (ixOut >= 0 && ixOut < w && (face === 0 ? xs[ixOut]! > box.x + box.width - 1e-4 : xs[ixOut]! < box.x + 1e-4)) {
      ixCandidates.push(ixOut);
    }
    if (allowInward && innerXs.length > 0) {
      ixCandidates.push(face === 0 ? innerXs[innerXs.length - 1]! : innerXs[0]!);
    }
    for (const ix of ixCandidates) {
      const gx = xs[ix]!;
      let addedDirect = 0;
      for (const iy of innerYs) {
        if (addedDirect >= 3) break;
        const gy = ys[iy]!;
        const bPt = boundaryFn(isSrc, face, gy);
        const stub =
          Math.abs(bPt.y - gy) < 0.05
            ? [bPt, { x: gx, y: gy }]
            : [bPt, { x: gx, y: bPt.y }, { x: gx, y: gy }];
        const before = ports.length;
        tryAdd(ix, iy, stub.length === 2 ? 0 : 1, face, stub, Math.abs(gy - prefPt.y) * 0.2);
        if (ports.length > before) addedDirect++;
      }
      for (const anchorY of Math.abs(prefY - cy) > 2 ? [prefY, cy] : [prefY]) {
        const bPt = boundaryFn(isSrc, face, anchorY);
        for (const iy of [iyTop, iyBot]) {
          if (iy < 0 || iy >= h) continue;
          const gy = ys[iy]!;
          const stub = [bPt, { x: gx, y: bPt.y }, { x: gx, y: gy }];
          const pen = Math.abs(anchorY - prefPt.y) * 0.2 + Math.abs(gy - bPt.y) + BEND_PENALTY * 0.6;
          tryAdd(ix, iy, 1, face, stub, pen);
        }
      }
    }
  }

  // Vertical faces: 2 = bottom, 3 = top
  for (const face of [2, 3] as const) {
    const iyCandidates: number[] = [];
    const iyOut = face === 2 ? iyBot : iyTop;
    if (iyOut >= 0 && iyOut < h && (face === 2 ? ys[iyOut]! > box.y + box.height - 1e-4 : ys[iyOut]! < box.y + 1e-4)) {
      iyCandidates.push(iyOut);
    }
    if (allowInward && innerYs.length > 0) {
      iyCandidates.push(face === 2 ? innerYs[innerYs.length - 1]! : innerYs[0]!);
    }
    for (const iy of iyCandidates) {
      const gy = ys[iy]!;
      let addedDirect = 0;
      for (const ix of innerXs) {
        if (addedDirect >= 3) break;
        const gx = xs[ix]!;
        const bPt = boundaryFn(isSrc, face, gx);
        const stub =
          Math.abs(bPt.x - gx) < 0.05
            ? [bPt, { x: gx, y: gy }]
            : [bPt, { x: bPt.x, y: gy }, { x: gx, y: gy }];
        const before = ports.length;
        tryAdd(ix, iy, stub.length === 2 ? 1 : 0, face, stub, Math.abs(gx - prefPt.x) * 0.2);
        if (ports.length > before) addedDirect++;
      }
      for (const anchorX of Math.abs(prefX - cx) > 2 ? [prefX, cx] : [prefX]) {
        const bPt = boundaryFn(isSrc, face, anchorX);
        for (const ix of [ixLeft, ixRight]) {
          if (ix < 0 || ix >= w) continue;
          const gx = xs[ix]!;
          const stub = [bPt, { x: bPt.x, y: gy }, { x: gx, y: gy }];
          const pen = Math.abs(anchorX - prefPt.x) * 0.2 + Math.abs(gx - bPt.x) + BEND_PENALTY * 0.6;
          tryAdd(ix, iy, 0, face, stub, pen);
        }
      }
    }
  }

  return ports;
}

function appendReversed(out: Point[], stub: readonly Point[]): void {
  for (let i = stub.length - 1; i >= 0; i--) out.push(stub[i]!);
}

// Tier 1: O(1) visibility queries for 0-, 1-, and outer-ring 2-bend connections between ports.
function tryDirectPortRoute(
  g: ChannelGrid,
  srcPorts: readonly GridPort[],
  dstPorts: readonly GridPort[],
  budget: LayoutBudget
): Point[] | null {
  const { xs, ys, w, h } = g;
  let bestCost = Infinity;
  let bestPts: Point[] | null = null;
  spend(budget, srcPorts.length * dstPorts.length + 1);

  for (let si = 0; si < srcPorts.length; si++) {
    const sp = srcPorts[si]!;
    const sx = xs[sp.ix]!;
    const sy = ys[sp.iy]!;
    for (let di = 0; di < dstPorts.length; di++) {
      const dp = dstPorts[di]!;
      const dx = xs[dp.ix]!;
      const dy = ys[dp.iy]!;
      const base = sp.penalty + dp.penalty + Math.abs(sx - dx) + Math.abs(sy - dy);
      if (base >= bestCost) continue;

      // Same point
      if (sp.ix === dp.ix && sp.iy === dp.iy) {
        const c = base + (sp.dir === dp.dir ? 0 : BEND_PENALTY);
        if (c < bestCost) {
          bestCost = c;
          const pts = [...sp.stub];
          appendReversed(pts, dp.stub);
          bestPts = pts;
        }
        continue;
      }

      // 0-bend straight horizontal or vertical
      if (sp.iy === dp.iy && isHClear(g, sp.ix, dp.ix, sp.iy)) {
        const c = base + (sp.dir === 0 ? 0 : BEND_PENALTY) + (dp.dir === 0 ? 0 : BEND_PENALTY);
        if (c < bestCost) {
          bestCost = c;
          const pts = [...sp.stub];
          appendReversed(pts, dp.stub);
          bestPts = pts;
        }
      }
      if (sp.ix === dp.ix && isVClear(g, sp.iy, dp.iy, sp.ix)) {
        const c = base + (sp.dir === 1 ? 0 : BEND_PENALTY) + (dp.dir === 1 ? 0 : BEND_PENALTY);
        if (c < bestCost) {
          bestCost = c;
          const pts = [...sp.stub];
          appendReversed(pts, dp.stub);
          bestPts = pts;
        }
      }

      // 1-bend L: H then V
      if (
        sp.ix !== dp.ix &&
        sp.iy !== dp.iy &&
        g.ptFree[sp.iy * w + dp.ix] === 1 &&
        isHClear(g, sp.ix, dp.ix, sp.iy) &&
        isVClear(g, sp.iy, dp.iy, dp.ix)
      ) {
        const c = base + BEND_PENALTY + (sp.dir === 0 ? 0 : BEND_PENALTY) + (dp.dir === 1 ? 0 : BEND_PENALTY);
        if (c < bestCost) {
          bestCost = c;
          const pts = [...sp.stub, { x: dx, y: sy }];
          appendReversed(pts, dp.stub);
          bestPts = pts;
        }
      }

      // 1-bend L: V then H
      if (
        sp.ix !== dp.ix &&
        sp.iy !== dp.iy &&
        g.ptFree[dp.iy * w + sp.ix] === 1 &&
        isVClear(g, sp.iy, dp.iy, sp.ix) &&
        isHClear(g, sp.ix, dp.ix, dp.iy)
      ) {
        const c = base + BEND_PENALTY + (sp.dir === 1 ? 0 : BEND_PENALTY) + (dp.dir === 0 ? 0 : BEND_PENALTY);
        if (c < bestCost) {
          bestCost = c;
          const pts = [...sp.stub, { x: sx, y: dy }];
          appendReversed(pts, dp.stub);
          bestPts = pts;
        }
      }

      // 2-bend via outer top/bottom rows
      for (const rIy of [0, h - 1]) {
        const ry = ys[rIy]!;
        const c =
          sp.penalty +
          dp.penalty +
          Math.abs(sy - ry) +
          Math.abs(sx - dx) +
          Math.abs(dy - ry) +
          BEND_PENALTY * 2 +
          (sp.dir === 1 ? 0 : BEND_PENALTY) +
          (dp.dir === 1 ? 0 : BEND_PENALTY);
        if (c < bestCost && isVClear(g, sp.iy, rIy, sp.ix) && isVClear(g, dp.iy, rIy, dp.ix) && isHClear(g, sp.ix, dp.ix, rIy)) {
          bestCost = c;
          const pts = [...sp.stub, { x: sx, y: ry }, { x: dx, y: ry }];
          appendReversed(pts, dp.stub);
          bestPts = pts;
        }
      }

      // 2-bend via outer left/right columns
      for (const rIx of [0, w - 1]) {
        const rx = xs[rIx]!;
        const c =
          sp.penalty +
          dp.penalty +
          Math.abs(sx - rx) +
          Math.abs(sy - dy) +
          Math.abs(dx - rx) +
          BEND_PENALTY * 2 +
          (sp.dir === 0 ? 0 : BEND_PENALTY) +
          (dp.dir === 0 ? 0 : BEND_PENALTY);
        if (c < bestCost && isHClear(g, sp.ix, rIx, sp.iy) && isHClear(g, dp.ix, rIx, dp.iy) && isVClear(g, sp.iy, dp.iy, rIx)) {
          bestCost = c;
          const pts = [...sp.stub, { x: rx, y: sy }, { x: rx, y: dy }];
          appendReversed(pts, dp.stub);
          bestPts = pts;
        }
      }
    }
  }
  return bestPts ? simplifyRoutePoints(bestPts) : null;
}

// Tier 2a: bounded bend-aware A* on the compressed orthogonal channel grid.
function runGridAStar(
  g: ChannelGrid,
  srcPorts: readonly GridPort[],
  dstPorts: readonly GridPort[],
  maxPops: number,
  budget: LayoutBudget
): { pts: Point[] | null; pops: number; exhausted: boolean } {
  const { xs, ys, w, h, ptFree, hFree, vFree, gScore, parent, seen, closed } = g;
  g.gen = (g.gen + 1) >>> 0;
  if (g.gen === 0) {
    seen.fill(0);
    closed.fill(0);
    g.gen = 1;
  }
  const gen = g.gen;

  const dstByCell = new Map<number, GridPort[]>();
  let minDstX = Infinity;
  let maxDstX = -Infinity;
  let minDstY = Infinity;
  let maxDstY = -Infinity;
  let minDstPen = Infinity;
  for (const dp of dstPorts) {
    const cell = dp.iy * w + dp.ix;
    const list = dstByCell.get(cell);
    if (list) list.push(dp);
    else dstByCell.set(cell, [dp]);
    const dx = xs[dp.ix]!;
    const dy = ys[dp.iy]!;
    if (dx < minDstX) minDstX = dx;
    if (dx > maxDstX) maxDstX = dx;
    if (dy < minDstY) minDstY = dy;
    if (dy > maxDstY) maxDstY = dy;
    if (dp.penalty < minDstPen) minDstPen = dp.penalty;
  }

  const heuristic = (ix: number, iy: number): number => {
    const x = xs[ix]!;
    const y = ys[iy]!;
    const dx = x < minDstX ? minDstX - x : x > maxDstX ? x - maxDstX : 0;
    const dy = y < minDstY ? minDstY - y : y > maxDstY ? y - maxDstY : 0;
    return dx + dy + minDstPen;
  };

  let heapState = g.heapState;
  let heapF = g.heapF;
  let heapSize = 0;

  const heapPush = (st: number, f: number): void => {
    if (heapSize >= heapState.length) {
      const nextState = new Int32Array(heapState.length * 2);
      const nextF = new Float64Array(heapF.length * 2);
      nextState.set(heapState);
      nextF.set(heapF);
      heapState = nextState;
      heapF = nextF;
      g.heapState = heapState;
      g.heapF = heapF;
    }
    let i = heapSize++;
    while (i > 0) {
      const p = (i - 1) >>> 1;
      if (heapF[p]! <= f) break;
      heapState[i] = heapState[p]!;
      heapF[i] = heapF[p]!;
      i = p;
    }
    heapState[i] = st;
    heapF[i] = f;
  };

  const heapPop = (): number => {
    const top = heapState[0]!;
    const lastSt = heapState[--heapSize]!;
    const lastF = heapF[heapSize]!;
    if (heapSize > 0) {
      let i = 0;
      const half = heapSize >>> 1;
      while (i < half) {
        let c = (i << 1) + 1;
        const r = c + 1;
        if (r < heapSize && heapF[r]! < heapF[c]!) c = r;
        if (lastF <= heapF[c]!) break;
        heapState[i] = heapState[c]!;
        heapF[i] = heapF[c]!;
        i = c;
      }
      heapState[i] = lastSt;
      heapF[i] = lastF;
    }
    return top;
  };

  const srcPortByState = new Map<number, GridPort>();
  for (const sp of srcPorts) {
    const st = ((sp.iy * w + sp.ix) << 1) | sp.dir;
    if (seen[st] !== gen || sp.penalty < gScore[st]!) {
      seen[st] = gen;
      gScore[st] = sp.penalty;
      parent[st] = -1;
      srcPortByState.set(st, sp);
      heapPush(st, sp.penalty + heuristic(sp.ix, sp.iy));
    }
  }

  let bestTotal = Infinity;
  let bestEndState = -1;
  let bestDstPort: GridPort | null = null;
  let pops = 0;
  let exhausted = false;

  const relax = (curSt: number, curG: number, curDir: number, nix: number, niy: number, ndir: number, dist: number): void => {
    const nCell = niy * w + nix;
    if (ptFree[nCell] !== 1) return;
    const nSt = (nCell << 1) | ndir;
    if (closed[nSt] === gen) return;
    const ng = curG + dist + (curDir === ndir ? 0 : BEND_PENALTY);
    if (ng >= bestTotal) return;
    if (seen[nSt] !== gen || ng < gScore[nSt]!) {
      seen[nSt] = gen;
      gScore[nSt] = ng;
      parent[nSt] = curSt;
      heapPush(nSt, ng + heuristic(nix, niy));
    }
  };

  while (heapSize > 0) {
    if (heapF[0]! >= bestTotal) break;
    if (pops >= maxPops) {
      exhausted = true;
      break;
    }
    const st = heapPop();
    if (closed[st] === gen) continue;
    closed[st] = gen;
    pops++;

    const curG = gScore[st]!;
    const cell = st >>> 1;
    const dir = st & 1;

    const goals = dstByCell.get(cell);
    if (goals) {
      for (const dp of goals) {
        const total = curG + dp.penalty + (dir === dp.dir ? 0 : BEND_PENALTY);
        if (total < bestTotal) {
          bestTotal = total;
          bestEndState = st;
          bestDstPort = dp;
        }
      }
    }

    const ix = cell % w;
    const iy = (cell - ix) / w;
    if (ix + 1 < w && hFree[cell] === 1) {
      relax(st, curG, dir, ix + 1, iy, 0, xs[ix + 1]! - xs[ix]!);
    }
    if (ix > 0 && hFree[cell - 1] === 1) {
      relax(st, curG, dir, ix - 1, iy, 0, xs[ix]! - xs[ix - 1]!);
    }
    if (iy + 1 < h && vFree[cell] === 1) {
      relax(st, curG, dir, ix, iy + 1, 1, ys[iy + 1]! - ys[iy]!);
    }
    if (iy > 0 && vFree[cell - w] === 1) {
      relax(st, curG, dir, ix, iy - 1, 1, ys[iy]! - ys[iy - 1]!);
    }
  }
  spend(budget, pops * 4 + srcPorts.length + dstPorts.length + 1);

  if (bestEndState === -1 || !bestDstPort) {
    return { pts: null, pops, exhausted };
  }

  const chain: Point[] = [];
  let cur = bestEndState;
  let startState = cur;
  while (cur !== -1) {
    startState = cur;
    const cell = cur >>> 1;
    const ix = cell % w;
    const iy = (cell - ix) / w;
    chain.push({ x: xs[ix]!, y: ys[iy]! });
    cur = parent[cur]!;
  }
  const sp = srcPortByState.get(startState);
  const pts: Point[] = sp ? [...sp.stub] : [];
  for (let i = chain.length - 1; i >= 0; i--) pts.push(chain[i]!);
  appendReversed(pts, bestDstPort.stub);
  return { pts: simplifyRoutePoints(pts), pops, exhausted: false };
}

// Compute clockwise perimeter position along the outer rectangle [x0, x1] x [y0, y1].
function ringPerimeter(x: number, y: number, x0: number, x1: number, y0: number, y1: number): { side: 0 | 1 | 2 | 3; pos: number } {
  const rw = x1 - x0;
  const rh = y1 - y0;
  if (Math.abs(y - y0) < 1e-4) return { side: 0, pos: x - x0 }; // top, left->right
  if (Math.abs(x - x1) < 1e-4) return { side: 1, pos: rw + (y - y0) }; // right, top->bottom
  if (Math.abs(y - y1) < 1e-4) return { side: 2, pos: rw + rh + (x1 - x) }; // bottom, right->left
  return { side: 3, pos: 2 * rw + rh + (y1 - y) }; // left, bottom->top
}

// Tier 2b: O(W + H) guaranteed obstacle-free route via cached multi-source escape to the outer ring.
function runOuterRingEscape(
  g: ChannelGrid,
  srcPorts: readonly GridPort[],
  dstPorts: readonly GridPort[],
  ringShift: number,
  budget: LayoutBudget
): Point[] | null {
  ensureEscapeTree(g, budget);
  const ep = g.escapeParent!;
  const ed = g.escapeDist!;
  const { xs, ys, w, h } = g;

  const pickBest = (ports: readonly GridPort[]): GridPort | null => {
    let best: GridPort | null = null;
    let bestScore = Infinity;
    for (const p of ports) {
      const idx = p.iy * w + p.ix;
      if (ep[idx] === -1) continue;
      const score = ed[idx]! * 40 + p.penalty;
      if (score < bestScore) {
        bestScore = score;
        best = p;
      }
    }
    return best;
  };

  const sp = pickBest(srcPorts);
  const dp = pickBest(dstPorts);
  if (!sp || !dp) return null;

  const trace = (startCell: number): number[] => {
    const seq: number[] = [];
    let c = startCell;
    while (c >= 0) {
      seq.push(c);
      const next = ep[c]!;
      if (next === -2) break;
      c = next;
    }
    return seq;
  };

  const sCells = trace(sp.iy * w + sp.ix);
  const dCells = trace(dp.iy * w + dp.ix);
  spend(budget, sCells.length + dCells.length + 8);

  // If the two escape paths share a cell before the ring, splice directly there.
  const dIndex = new Map<number, number>();
  for (let i = 0; i < dCells.length; i++) dIndex.set(dCells[i]!, i);
  for (let i = 0; i < sCells.length; i++) {
    const j = dIndex.get(sCells[i]!);
    if (j !== undefined) {
      const pts: Point[] = [...sp.stub];
      for (let k = 0; k <= i; k++) {
        const c = sCells[k]!;
        pts.push({ x: xs[c % w]!, y: ys[Math.floor(c / w)]! });
      }
      for (let k = j - 1; k >= 0; k--) {
        const c = dCells[k]!;
        pts.push({ x: xs[c % w]!, y: ys[Math.floor(c / w)]! });
      }
      appendReversed(pts, dp.stub);
      return simplifyRoutePoints(pts);
    }
  }

  const x0 = xs[0]!;
  const x1 = xs[w - 1]!;
  const y0 = ys[0]!;
  const y1 = ys[h - 1]!;
  const sRingCell = sCells.at(-1)!;
  const dRingCell = dCells.at(-1)!;
  const sRx = xs[sRingCell % w]!;
  const sRy = ys[Math.floor(sRingCell / w)]!;
  const dRx = xs[dRingCell % w]!;
  const dRy = ys[Math.floor(dRingCell / w)]!;

  const sP = ringPerimeter(sRx, sRy, x0, x1, y0, y1);
  const dP = ringPerimeter(dRx, dRy, x0, x1, y0, y1);
  const ox0 = x0 - ringShift;
  const ox1 = x1 + ringShift;
  const oy0 = y0 - ringShift;
  const oy1 = y1 + ringShift;
  const pushOut = (x: number, y: number, side: 0 | 1 | 2 | 3): Point =>
    side === 0 ? { x, y: oy0 } : side === 1 ? { x: ox1, y } : side === 2 ? { x, y: oy1 } : { x: ox0, y };

  const sOut = pushOut(sRx, sRy, sP.side);
  const dOut = pushOut(dRx, dRy, dP.side);
  const corners: readonly Point[] = [
    { x: ox1, y: oy0 }, // corner after side 0 (top-right)
    { x: ox1, y: oy1 }, // corner after side 1 (bottom-right)
    { x: ox0, y: oy1 }, // corner after side 2 (bottom-left)
    { x: ox0, y: oy0 }, // corner after side 3 (top-left)
  ];

  const perim = 2 * (x1 - x0 + y1 - y0);
  const cwDist = (dP.pos - sP.pos + perim) % perim;
  const goCw = cwDist <= perim - cwDist;

  const ringPts: Point[] = [sOut];
  if (sP.side !== dP.side) {
    let side = sP.side;
    while (side !== dP.side) {
      if (goCw) {
        ringPts.push(corners[side]!);
        side = ((side + 1) & 3) as 0 | 1 | 2 | 3;
      } else {
        side = ((side + 3) & 3) as 0 | 1 | 2 | 3;
        ringPts.push(corners[side]!);
      }
    }
  }
  ringPts.push(dOut);

  const pts: Point[] = [...sp.stub];
  for (const c of sCells) pts.push({ x: xs[c % w]!, y: ys[Math.floor(c / w)]! });
  for (const rp of ringPts) pts.push(rp);
  for (let i = dCells.length - 1; i >= 0; i--) {
    const c = dCells[i]!;
    pts.push({ x: xs[c % w]!, y: ys[Math.floor(c / w)]! });
  }
  appendReversed(pts, dp.stub);
  return simplifyRoutePoints(pts);
}

export interface OrthogonalRouter {
  routeEdge(
    srcBox: RectBox,
    dstBox: RectBox,
    srcId: string,
    srcIsSg: boolean,
    dstId: string,
    dstIsSg: boolean,
    prefSrcPt: Point,
    prefDstPt: Point,
    isHoriz: boolean,
    isRev: boolean,
    isBack: boolean,
    boundaryFn: (isSrc: boolean, face: 0 | 1 | 2 | 3, coord: number) => Point
  ): Point[] | null;
  routeSelfLoop(
    srcBox: RectBox,
    srcId: string,
    srcIsSg: boolean,
    isHoriz: boolean,
    loopIndex: number,
    boundaryFn: (isSrc: boolean, face: 0 | 1 | 2 | 3, coord: number) => Point,
    hasConflict?: ((pts: readonly Point[]) => boolean) | undefined
  ): Point[] | null;
}

export function createOrthogonalRouter(
  allObstacles: readonly RoutingObstacle[],
  seedBoxes: readonly RectBox[],
  budget: LayoutBudget
): OrthogonalRouter {
  const grids = new Map<number, ChannelGrid>();
  let totalAStarPops = 0;
  let outerRingSeq = 0;

  const getGrid = (pad: number): ChannelGrid => {
    let g = grids.get(pad);
    if (!g) {
      g = buildChannelGrid(allObstacles, seedBoxes, pad, budget);
      grids.set(pad, g);
    }
    return g;
  };

  const pads: readonly number[] = [6, 1.5, 0.25];

  const routeWithPorts = (
    g: ChannelGrid,
    srcPorts: readonly GridPort[],
    dstPorts: readonly GridPort[]
  ): Point[] | null => {
    if (srcPorts.length === 0 || dstPorts.length === 0) return null;
    const direct = tryDirectPortRoute(g, srcPorts, dstPorts, budget);
    if (direct) return direct;
    if (totalAStarPops < MAX_TOTAL_ASTAR_POPS) {
      const res = runGridAStar(g, srcPorts, dstPorts, MAX_ASTAR_POPS, budget);
      totalAStarPops += res.pops;
      if (res.pts) return res.pts;
      if (!res.exhausted) return null;
    }
    const ringShift = (outerRingSeq++ % 24) * 8;
    return runOuterRingEscape(g, srcPorts, dstPorts, ringShift, budget);
  };

  return {
    routeEdge(
      srcBox,
      dstBox,
      srcId,
      srcIsSg,
      dstId,
      dstIsSg,
      prefSrcPt,
      prefDstPt,
      isHoriz,
      isRev,
      isBack,
      boundaryFn
    ) {
      const prefSrcFace: 0 | 1 | 2 | 3 = isHoriz ? (isRev ? 1 : 0) : isRev ? 3 : 2;
      const prefDstFace: 0 | 1 | 2 | 3 = (prefSrcFace ^ 1) as 0 | 1 | 2 | 3;
      const boxesOverlap =
        srcBox.x < dstBox.x + dstBox.width &&
        dstBox.x < srcBox.x + srcBox.width &&
        srcBox.y < dstBox.y + dstBox.height &&
        dstBox.y < srcBox.y + srcBox.height;

      for (const pad of pads) {
        const g = getGrid(pad);
        const srcPorts = collectPorts(
          g, srcBox, prefSrcPt, prefSrcFace, isBack, true, boundaryFn,
          allObstacles, srcId, srcIsSg, dstId, dstIsSg, srcIsSg && boxesOverlap, budget
        );
        const dstPorts = collectPorts(
          g, dstBox, prefDstPt, prefDstFace, isBack, false, boundaryFn,
          allObstacles, srcId, srcIsSg, dstId, dstIsSg, dstIsSg && boxesOverlap, budget
        );
        const pts = routeWithPorts(g, srcPorts, dstPorts);
        if (pts && pts.length >= 2) return pts;
      }
      return null;
    },

    routeSelfLoop(srcBox, srcId, srcIsSg, isHoriz, loopIndex, boundaryFn, hasConflict) {
      const b = srcBox;
      const baseReach = 34 + loopIndex * 24;
      const sides: ReadonlyArray<0 | 1 | 2 | 3> = isHoriz ? [2, 3, 0, 1] : [0, 1, 2, 3];
      let firstClear: Point[] | null = null;

      for (const pad of [4, 1.5, 0.25]) {
        for (const face of sides) {
          // Find nearest obstacle clearance directly facing this side.
          let gap = baseReach + pad + 4;
          for (let i = 0; i < allObstacles.length; i++) {
            const obs = allObstacles[i]!;
            if (obs.id === srcId && obs.isSg === srcIsSg) continue;
            const r = obs.box;
            if (face === 0 || face === 1) {
              if (r.y + r.height + pad <= b.y || r.y - pad >= b.y + b.height) continue;
              const d = face === 0 ? r.x - (b.x + b.width) : b.x - (r.x + r.width);
              if (d >= 0 && d < gap) gap = d;
            } else {
              if (r.x + r.width + pad <= b.x || r.x - pad >= b.x + b.width) continue;
              const d = face === 2 ? r.y - (b.y + b.height) : b.y - (r.y + r.height);
              if (d >= 0 && d < gap) gap = d;
            }
          }
          spend(budget, allObstacles.length + 1);

          const maxSafe = gap - pad - 2;
          const reaches = [baseReach, 26, 20, 14, 10, maxSafe].filter(
            (r, idx, arr) => r >= 4 && r <= Math.max(baseReach, maxSafe) && arr.indexOf(r) === idx
          );
          if (hasConflict) {
            for (let r = Math.floor(maxSafe); r >= 4 && reaches.length < 32; r -= 4) {
              if (r <= Math.max(baseReach, maxSafe) && !reaches.includes(r)) reaches.push(r);
            }
          }
          for (const reach of reaches) {
            let cand: Point[];
            if (face === 0 || face === 1) {
              const sx = face === 0 ? b.x + b.width : b.x;
              const ox = face === 0 ? sx + reach : sx - reach;
              const y1 = b.y + b.height * 0.32;
              const y2 = b.y + b.height * 0.68;
              cand = [{ x: sx, y: y1 }, { x: ox, y: y1 }, { x: ox, y: y2 }, { x: sx, y: y2 }];
            } else {
              const sy = face === 2 ? b.y + b.height : b.y;
              const oy = face === 2 ? sy + reach : sy - reach;
              const x1 = b.x + b.width * 0.68;
              const x2 = b.x + b.width * 0.32;
              cand = [{ x: x1, y: sy }, { x: x1, y: oy }, { x: x2, y: oy }, { x: x2, y: sy }];
            }
            if (!polylineEntersAny(cand, allObstacles, srcId, srcIsSg, srcId, srcIsSg, pad, budget)) {
              if (!hasConflict || !hasConflict(cand)) return cand;
              if (!firstClear) firstClear = cand;
            }
          }
        }
      }

      // Final fallback: route between two adjacent faces on the channel grid.
      for (const pad of pads) {
        const g = getGrid(pad);
        const allPorts = collectPorts(
          g, b, { x: b.x + b.width, y: b.y + b.height * 0.35 }, sides[0]!, false, true, boundaryFn,
          allObstacles, srcId, srcIsSg, srcId, srcIsSg, false, budget
        );
        if (allPorts.length >= 2) {
          const firstFace = allPorts[0]!.face;
          const sp = allPorts.filter((p) => p.face === firstFace);
          const dp = allPorts.filter((p) => p.face !== firstFace);
          if (dp.length > 0) {
            const pts = routeWithPorts(g, sp, dp);
            if (pts && pts.length >= 3) return pts;
          }
        }
      }
      return firstClear;
    },
  };
}

function segmentEntersRawRect(
  ax: number, ay: number, bx: number, by: number,
  minX: number, maxX: number, minY: number, maxY: number
): boolean {
  if ((ax > bx ? ax : bx) <= minX || (ax < bx ? ax : bx) >= maxX || (ay > by ? ay : by) <= minY || (ay < by ? ay : by) >= maxY) {
    return false;
  }
  const dx = bx - ax;
  const dy = by - ay;
  let t0 = 0;
  let t1 = 1;
  if (Math.abs(dx) < 1e-9) {
    if (ax <= minX || ax >= maxX) return false;
  } else {
    const inv = 1 / dx;
    let r0 = (minX - ax) * inv;
    let r1 = (maxX - ax) * inv;
    if (r0 > r1) { const tmp = r0; r0 = r1; r1 = tmp; }
    if (r0 > t0) t0 = r0;
    if (r1 < t1) t1 = r1;
    if (t0 >= t1) return false;
  }
  if (Math.abs(dy) < 1e-9) {
    if (ay <= minY || ay >= maxY) return false;
  } else {
    const inv = 1 / dy;
    let r0 = (minY - ay) * inv;
    let r1 = (maxY - ay) * inv;
    if (r0 > r1) { const tmp = r0; r0 = r1; r1 = tmp; }
    if (r0 > t0) t0 = r0;
    if (r1 < t1) t1 = r1;
    if (t0 >= t1) return false;
  }
  return t0 < t1;
}

// Conservative flatness-based de Casteljau intersection check against an already-shrunk rect.
// `steps[0]` caps subdivisions per (curve, box) pair, returning true conservatively if exhausted.
function quadEntersRect(
  x0: number, y0: number, x1: number, y1: number, x2: number, y2: number,
  rx0: number, rx1: number, ry0: number, ry1: number, depth: number, steps: [number]
): boolean {
  const minX = Math.min(x0, x1, x2);
  const maxX = Math.max(x0, x1, x2);
  const minY = Math.min(y0, y1, y2);
  const maxY = Math.max(y0, y1, y2);
  if (maxX <= rx0 || minX >= rx1 || maxY <= ry0 || minY >= ry1) return false;
  // Max deviation from chord is <= 0.25 * max(|2*x1 - x0 - x2|, |2*y1 - y0 - y2|).
  if (Math.abs(2 * x1 - x0 - x2) <= 1.0 && Math.abs(2 * y1 - y0 - y2) <= 1.0) {
    return segmentEntersRawRect(x0, y0, x2, y2, rx0, rx1, ry0, ry1);
  }
  if (depth <= 0 || steps[0] <= 0) return true;
  steps[0]--;
  const x01 = (x0 + x1) * 0.5;
  const y01 = (y0 + y1) * 0.5;
  const x12 = (x1 + x2) * 0.5;
  const y12 = (y1 + y2) * 0.5;
  const x012 = (x01 + x12) * 0.5;
  const y012 = (y01 + y12) * 0.5;
  if (x012 > rx0 && x012 < rx1 && y012 > ry0 && y012 < ry1) return true;
  return (
    quadEntersRect(x0, y0, x01, y01, x012, y012, rx0, rx1, ry0, ry1, depth - 1, steps) ||
    quadEntersRect(x012, y012, x12, y12, x2, y2, rx0, rx1, ry0, ry1, depth - 1, steps)
  );
}

function cubicEntersRect(
  x0: number, y0: number, x1: number, y1: number, x2: number, y2: number, x3: number, y3: number,
  rx0: number, rx1: number, ry0: number, ry1: number, depth: number, steps: [number]
): boolean {
  const minX = Math.min(x0, x1, x2, x3);
  const maxX = Math.max(x0, x1, x2, x3);
  const minY = Math.min(y0, y1, y2, y3);
  const maxY = Math.max(y0, y1, y2, y3);
  if (maxX <= rx0 || minX >= rx1 || maxY <= ry0 || minY >= ry1) return false;
  // Wang's bound: max deviation from chord is <= 0.25 * max(|3*p1 - 2*p0 - p3|, |3*p2 - p0 - 2*p3|).
  const fx = Math.max(Math.abs(3 * x1 - 2 * x0 - x3), Math.abs(3 * x2 - x0 - 2 * x3));
  const fy = Math.max(Math.abs(3 * y1 - 2 * y0 - y3), Math.abs(3 * y2 - y0 - 2 * y3));
  if (fx <= 1.0 && fy <= 1.0) {
    return segmentEntersRawRect(x0, y0, x3, y3, rx0, rx1, ry0, ry1);
  }
  if (depth <= 0 || steps[0] <= 0) return true;
  steps[0]--;
  const x01 = (x0 + x1) * 0.5;
  const y01 = (y0 + y1) * 0.5;
  const x12 = (x1 + x2) * 0.5;
  const y12 = (y1 + y2) * 0.5;
  const x23 = (x2 + x3) * 0.5;
  const y23 = (y2 + y3) * 0.5;
  const x012 = (x01 + x12) * 0.5;
  const y012 = (y01 + y12) * 0.5;
  const x123 = (x12 + x23) * 0.5;
  const y123 = (y12 + y23) * 0.5;
  const midX = (x012 + x123) * 0.5;
  const midY = (y012 + y123) * 0.5;
  if (midX > rx0 && midX < rx1 && midY > ry0 && midY < ry1) return true;
  return (
    cubicEntersRect(x0, y0, x01, y01, x012, y012, midX, midY, rx0, rx1, ry0, ry1, depth - 1, steps) ||
    cubicEntersRect(midX, midY, x123, y123, x23, y23, x3, y3, rx0, rx1, ry0, ry1, depth - 1, steps)
  );
}

const MAX_CURVE_SUBDIVS = 96;

function quadHitsBoxes(
  x0: number, y0: number, x1: number, y1: number, x2: number, y2: number,
  boxes: readonly RectBox[], shrink: number, budget?: LayoutBudget
): boolean {
  let work = 0;
  for (let i = 0; i < boxes.length; i++) {
    const r = boxes[i]!;
    const rx0 = r.x + shrink;
    const rx1 = r.x + r.width - shrink;
    const ry0 = r.y + shrink;
    const ry1 = r.y + r.height - shrink;
    if (rx0 >= rx1 || ry0 >= ry1) continue;
    const steps: [number] = [MAX_CURVE_SUBDIVS];
    const hit = quadEntersRect(x0, y0, x1, y1, x2, y2, rx0, rx1, ry0, ry1, 12, steps);
    work += 1 + (MAX_CURVE_SUBDIVS - steps[0]);
    if (hit) {
      spend(budget, work);
      return true;
    }
  }
  spend(budget, work + 1);
  return false;
}

function cubicHitsBoxes(
  x0: number, y0: number, x1: number, y1: number, x2: number, y2: number, x3: number, y3: number,
  boxes: readonly RectBox[], shrink: number, budget?: LayoutBudget
): boolean {
  let work = 0;
  for (let i = 0; i < boxes.length; i++) {
    const r = boxes[i]!;
    const rx0 = r.x + shrink;
    const rx1 = r.x + r.width - shrink;
    const ry0 = r.y + shrink;
    const ry1 = r.y + r.height - shrink;
    if (rx0 >= rx1 || ry0 >= ry1) continue;
    const steps: [number] = [MAX_CURVE_SUBDIVS];
    const hit = cubicEntersRect(x0, y0, x1, y1, x2, y2, x3, y3, rx0, rx1, ry0, ry1, 12, steps);
    work += 1 + (MAX_CURVE_SUBDIVS - steps[0]);
    if (hit) {
      spend(budget, work);
      return true;
    }
  }
  spend(budget, work + 1);
  return false;
}

function standardCurvedHitsBoxes(
  pts: readonly Point[], boxes: readonly RectBox[], shrink: number, budget?: LayoutBudget
): boolean {
  if (boxes.length === 0 || pts.length < 3) return false;
  if (pts.length === 3) {
    const [p0, p1, p2] = pts;
    return quadHitsBoxes(p0!.x, p0!.y, p1!.x, p1!.y, p2!.x, p2!.y, boxes, shrink, budget);
  }
  if (pts.length === 4) {
    const [p0, p1, p2, p3] = pts;
    return cubicHitsBoxes(p0!.x, p0!.y, p1!.x, p1!.y, p2!.x, p2!.y, p3!.x, p3!.y, boxes, shrink, budget);
  }
  let prevX = (pts[0]!.x + pts[1]!.x) * 0.5;
  let prevY = (pts[0]!.y + pts[1]!.y) * 0.5;
  for (let i = 1; i < pts.length - 1; i++) {
    const curr = pts[i]!;
    const next = pts[i + 1]!;
    const midX = (curr.x + next.x) * 0.5;
    const midY = (curr.y + next.y) * 0.5;
    if (quadHitsBoxes(prevX, prevY, curr.x, curr.y, midX, midY, boxes, shrink, budget)) return true;
    prevX = midX;
    prevY = midY;
  }
  return false;
}

function buildRoundedCornerPath(
  pts: readonly Point[], maxRadius: number, near: readonly RectBox[], shrink: number, budget?: LayoutBudget
): string {
  const parts: string[] = [`M${fmt(pts[0]!.x)},${fmt(pts[0]!.y)}`];
  for (let i = 1; i < pts.length - 1; i++) {
    const prev = pts[i - 1]!;
    const curr = pts[i]!;
    const next = pts[i + 1]!;
    const d1 = Math.hypot(curr.x - prev.x, curr.y - prev.y);
    const d2 = Math.hypot(next.x - curr.x, next.y - curr.y);
    let r = Math.min(maxRadius, d1 / 2, d2 / 2);
    if (r < 1) {
      parts.push(`L${fmt(curr.x)},${fmt(curr.y)}`);
      continue;
    }
    const ux1 = (curr.x - prev.x) / d1;
    const uy1 = (curr.y - prev.y) / d1;
    const ux2 = (next.x - curr.x) / d2;
    const uy2 = (next.y - curr.y) / d2;
    let bx = curr.x - ux1 * r;
    let by = curr.y - uy1 * r;
    let ax = curr.x + ux2 * r;
    let ay = curr.y + uy2 * r;
    while (near.length > 0 && r >= 1 && quadHitsBoxes(bx, by, curr.x, curr.y, ax, ay, near, shrink, budget)) {
      r *= 0.5;
      bx = curr.x - ux1 * r;
      by = curr.y - uy1 * r;
      ax = curr.x + ux2 * r;
      ay = curr.y + uy2 * r;
    }
    if (r < 1) {
      parts.push(`L${fmt(curr.x)},${fmt(curr.y)}`);
    } else {
      parts.push(`L${fmt(bx)},${fmt(by)} Q${fmt(curr.x)},${fmt(curr.y)} ${fmt(ax)},${fmt(ay)}`);
    }
  }
  const last = pts.at(-1)!;
  parts.push(`L${fmt(last.x)},${fmt(last.y)}`);
  return parts.join(' ');
}

// Build an SVG path matching the existing orthogonal/curved look verbatim when unobstructed,
// tightening corner rounding only where a curve would otherwise cut inside an unrelated node.
export function buildSafeEdgePath(
  pts: readonly Point[],
  routing: EdgeRoutingStyle,
  obstacles: readonly RoutingObstacle[],
  fromId: string,
  fromIsSg: boolean,
  toId: string,
  toIsSg: boolean,
  budget?: LayoutBudget
): string {
  if (pts.length < 2) return '';
  if (pts.length === 2) {
    return `M${fmt(pts[0]!.x)},${fmt(pts[0]!.y)} L${fmt(pts[1]!.x)},${fmt(pts[1]!.y)}`;
  }

  let minX = Infinity;
  let maxX = -Infinity;
  let minY = Infinity;
  let maxY = -Infinity;
  for (let i = 0; i < pts.length; i++) {
    const p = pts[i]!;
    if (p.x < minX) minX = p.x;
    if (p.x > maxX) maxX = p.x;
    if (p.y < minY) minY = p.y;
    if (p.y > maxY) maxY = p.y;
  }

  const shrink = 0.5;
  const near: RectBox[] = [];
  for (let i = 0; i < obstacles.length; i++) {
    const obs = obstacles[i]!;
    if ((obs.id === fromId && obs.isSg === fromIsSg) || (obs.id === toId && obs.isSg === toIsSg)) {
      continue;
    }
    const r = obs.box;
    if (maxX <= r.x + shrink || minX >= r.x + r.width - shrink || maxY <= r.y + shrink || minY >= r.y + r.height - shrink) {
      continue;
    }
    near.push(r);
  }

  spend(budget, obstacles.length + pts.length + 1);
  if (routing === 'curved') {
    if (!standardCurvedHitsBoxes(pts, near, shrink, budget)) {
      if (pts.length === 3) {
        const [p0, p1, p2] = pts;
        return `M${fmt(p0!.x)},${fmt(p0!.y)} Q${fmt(p1!.x)},${fmt(p1!.y)} ${fmt(p2!.x)},${fmt(p2!.y)}`;
      }
      if (pts.length === 4) {
        const [p0, p1, p2, p3] = pts;
        return `M${fmt(p0!.x)},${fmt(p0!.y)} C${fmt(p1!.x)},${fmt(p1!.y)} ${fmt(p2!.x)},${fmt(p2!.y)} ${fmt(p3!.x)},${fmt(p3!.y)}`;
      }
      const parts: string[] = [`M${fmt(pts[0]!.x)},${fmt(pts[0]!.y)}`];
      const firstMid = { x: (pts[0]!.x + pts[1]!.x) / 2, y: (pts[0]!.y + pts[1]!.y) / 2 };
      parts.push(`L${fmt(firstMid.x)},${fmt(firstMid.y)}`);
      for (let i = 1; i < pts.length - 1; i++) {
        const curr = pts[i]!;
        const next = pts[i + 1]!;
        const mid = { x: (curr.x + next.x) / 2, y: (curr.y + next.y) / 2 };
        parts.push(`Q${fmt(curr.x)},${fmt(curr.y)} ${fmt(mid.x)},${fmt(mid.y)}`);
      }
      const last = pts.at(-1)!;
      parts.push(`L${fmt(last.x)},${fmt(last.y)}`);
      return parts.join(' ');
    }
    return buildRoundedCornerPath(pts, 48, near, shrink, budget);
  }

  return buildRoundedCornerPath(pts, 10, near, shrink, budget);
}
