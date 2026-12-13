// The desktop and browser share the same layout rules for orientation,
// the balanced-row tile solver, band and mosaic geometry, the IDLE title and dot field, type
// sizes and label forms. Pure functions: geometry is integer device pixels, so the desktop and
// the mirror produce bit-identical edges (the JSON fixtures in crates/lighter-ui/tests/fixtures
// prove it).

export const IDLE = 'idle';
export const SINGLE = 'single';
export const DUAL = 'dual';
export const ROW = 'row';
export const GRID = 'grid';
export const MOSAIC = 'mosaic';

export const LANDSCAPE = 'landscape';
export const PORTRAIT = 'portrait';

/** Fill orders of a mosaic band: columns left → right, or rows top → bottom. */
export const COL_MAJOR = 0;
export const ROW_MAJOR = 1;

/** Largest file count that still gets individual tiles (and previews). */
export const TILE_LIMIT = 100;
/** Tiles narrower or shorter than this fall back to the compact mosaic… */
export const TILE_MIN = 24;
/** …and return once every tile would be at least this large. */
export const TILE_MIN_EXIT = 28;
/** Remembered rows survive while every tile side stays at least this. */
export const TILE_MIN_KEEP = 20;
/** Remembered row count survives while it costs at most this much more than the best. */
export const ROW_HYSTERESIS = 0.1;
/** Orientation flips past w/h = 1.15 (and back below 1/1.15). */
export const ORIENTATION_RATIO = 1.15;
/** The target aspect exponent is 0.46 at 920 by 336 and 1 for a square. */
export const KAPPA = Math.log(1 / 0.46) / Math.log(920 / 336);
/** Shortest band a group keeps, logical px (scaled and capped by the band count). */
export const BAND_MIN_LENGTH = 4;
/** Minimum and aggregated mosaic pitch, logical px. */
export const MIN_CELL = 2;
export const AGGREGATE_PITCH = 6;
/** IDLE field mask radii cap, logical px. */
export const FIELD_RADIUS_CAP = 640;
/** Mask ellipse radius along the slab's long and short axis, as a fraction of that side. */
export const FIELD_LONG_AXIS = 0.58;
export const FIELD_SHORT_AXIS = 0.52;
/** IDLE title sizes: T_win ∈ {32, 36, …, 56}. */
export const TITLE_MIN = 32;
export const TITLE_MAX = 56;
/** Reference title size at 920 × 336; the title block scales with k = T / 44. */
export const TITLE_REF = 44;
/** A roomier label form returns only with this much to spare. */
export const LABEL_SPARE = 8;
/** Slab content inset, logical px. */
export const INSET = 20;

const EPS = 1e-9;

export function tierFor(n) {
  if (n <= 0) return IDLE;
  if (n === 1) return SINGLE;
  if (n === 2) return DUAL;
  if (n <= 10) return ROW;
  if (n <= TILE_LIMIT) return GRID;
  return MOSAIC;
}

// ---- orientation and the tile solver ------------------------------------------------

/**
 * Orientation with hysteresis: the first layout is Landscape for w/h ≥ 1; Landscape turns
 * Portrait below 1/1.15 and Portrait turns Landscape above 1.15.
 */
export function nextOrientation(prev, w, h) {
  const a = aspectOf(w, h);
  if (prev === LANDSCAPE) return a < 1 / ORIENTATION_RATIO ? PORTRAIT : LANDSCAPE;
  if (prev === PORTRAIT) return a > ORIENTATION_RATIO ? LANDSCAPE : PORTRAIT;
  return a >= 1 ? LANDSCAPE : PORTRAIT;
}

function aspectOf(w, h) {
  if (!(w > 0) && !(h > 0)) return 1;
  if (!(h > 0)) return Infinity;
  return Math.max(0, w) / h;
}

/** Target tile w/h for a slab of aspect `a`: τ(a) = clamp(a, 1/4, 4)^−κ, τ(1/a) = 1/τ(a). */
export function tau(a) {
  return Math.min(4, Math.max(0.25, a)) ** -KAPPA;
}

/** Cost and shape of `rows` balanced rows for `n` tiles in a w × h slab (logical px). */
export function rowCost(n, w, h, rows, target = tau(aspectOf(w, h))) {
  const k = Math.ceil(n / rows);
  const short = rows * k - n;
  const rowH = h / rows;
  const misfit = (c) => Math.abs(Math.log(w / c / rowH / target));
  let cost = ((rows - short) * k * misfit(k) + (short > 0 ? short * (k - 1) * misfit(k - 1) : 0)) / n;
  if (short > 0) cost += 0.5 * Math.log(k / (k - 1));
  return { rows, k, short, cost, minSide: Math.min(rowH, w / k) };
}

/** The least-cost row count with every tile side ≥ `minSide`; ties: fewer rows in Landscape, more in Portrait. */
function bestGrid(n, w, h, orientation, target, minSide) {
  let best = null;
  for (let rows = 1; rows <= n; rows += 1) {
    const c = rowCost(n, w, h, rows, target);
    if (!(c.minSide >= minSide)) continue;
    if (!best || c.cost < best.cost - EPS || (Math.abs(c.cost - best.cost) < EPS && orientation === PORTRAIT)) best = c;
  }
  return best;
}

/**
 * Balanced rows for 3 ≤ n ≤ 100 tiles. Feasibility has hysteresis on both sides:
 * fresh (no `prevRows`), the least-cost row count with every side ≥ TILE_MIN (24); remembered
 * rows survive while every side is ≥ TILE_MIN_KEEP (20), and only a row count whose sides are
 * ≥ TILE_MIN_EXIT (28) and that costs more than ROW_HYSTERESIS less displaces them; leaving the
 * compact mosaic (`compact`) needs every side ≥ 28. Returns `{ rows, k, short, cost, minSide }`,
 * or null when no row count qualifies (compact mosaic). Mirrors `solve_grid` in lighter-ui.
 */
export function solveGrid(n, w, h, orientation, prevRows = 0, compact = false) {
  const target = tau(aspectOf(w, h));
  const remembered = prevRows >= 1 && prevRows <= n ? rowCost(n, w, h, prevRows, target) : null;
  if (!compact && remembered && remembered.minSide >= TILE_MIN_KEEP) {
    const better = bestGrid(n, w, h, orientation, target, TILE_MIN_EXIT);
    return better && remembered.cost > better.cost + ROW_HYSTERESIS ? better : remembered;
  }
  const minSide = compact ? TILE_MIN_EXIT : TILE_MIN;
  const best = bestGrid(n, w, h, orientation, target, minSide);
  if (!best) return null;
  if (remembered && remembered.rows !== best.rows && remembered.minSide >= minSide && remembered.cost <= best.cost + ROW_HYSTERESIS) return remembered;
  return best;
}

/** Row structure of a grid: full rows of `k` on top, `short` rows of k − 1 last. */
export function gridSpec(n, rows) {
  const k = Math.ceil(n / rows);
  return { n, rows, k, short: rows * k - n };
}

/** Grid for N = 1 (the slab) and N = 2 (halves along the orientation). */
function fixedGrid(n, orientation) {
  if (n === 1) return gridSpec(1, 1);
  return gridSpec(2, orientation === PORTRAIT ? 2 : 1);
}

export function rowLength(spec, r) {
  return r < spec.rows - spec.short ? spec.k : spec.k - 1;
}

export function rowStart(spec, r) {
  const full = spec.rows - spec.short;
  return r < full ? r * spec.k : full * spec.k + (r - full) * (spec.k - 1);
}

export function rowOf(spec, i) {
  const full = spec.rows - spec.short;
  return i < full * spec.k ? Math.floor(i / spec.k) : full + Math.floor((i - full * spec.k) / (spec.k - 1));
}

/** Keep previous layout decisions while the window stays within the tolerance. */
export function layoutMemory() {
  return { orientation: null, grid: null, compact: false, titleWin: 0 };
}

/**
 * The slab arrangement for `n` files in a w × h logical slab, updating `memory`:
 * `{ tier, orientation, spec }` for tiles, `{ tier, orientation, compact: true }` when no
 * balanced row set keeps tiles ≥ 24 (one mosaic square per file), `{ tier: MOSAIC, … }` above
 * 100 files.
 */
export function resolveLayout(n, w, h, memory) {
  const orientation = nextOrientation(memory.orientation, w, h);
  memory.orientation = orientation;
  const tier = tierFor(n);
  if (tier === IDLE || tier === MOSAIC) return { tier, orientation };
  if (n <= 2) {
    memory.compact = false;
    return { tier, orientation, spec: fixedGrid(n, orientation) };
  }
  const prev = memory.grid && memory.grid.n === n ? memory.grid.rows : 0;
  const solved = solveGrid(n, w, h, orientation, prev, memory.compact);
  if (!solved) {
    memory.compact = true;
    return { tier, orientation, compact: true };
  }
  memory.compact = false;
  memory.grid = { n, rows: solved.rows };
  return { tier, orientation, spec: gridSpec(n, solved.rows) };
}

/** `floor(i·L/n + 0.5)` in exact integer arithmetic. */
export function partitionEdge(i, length, n) {
  return Math.floor((2 * i * length + n) / (2 * n));
}

/**
 * Tile rectangles in integer device px: row edges `y0 + floor(r·H/R + 0.5)`, tile edges
 * `x0 + floor(i·W/c + 0.5)`; shared edges are bit-identical and the tiles cover the slab.
 */
export function tileRects(spec, wPx, hPx, x0 = 0, y0 = 0) {
  const rects = [];
  for (let r = 0; r < spec.rows; r += 1) {
    const top = y0 + partitionEdge(r, hPx, spec.rows);
    const bottom = y0 + partitionEdge(r + 1, hPx, spec.rows);
    const c = rowLength(spec, r);
    for (let i = 0; i < c; i += 1) {
      const left = x0 + partitionEdge(i, wPx, c);
      const right = x0 + partitionEdge(i + 1, wPx, c);
      rects.push({ x: left, y: top, w: right - left, h: bottom - top });
    }
  }
  return rects;
}

/** Tile under slab-local device px (x, y) in O(1), or -1 outside the slab. */
export function hitTile(spec, wPx, hPx, x, y) {
  if (!(x >= 0 && y >= 0 && x < wPx && y < hPx)) return -1;
  const R = spec.rows;
  let r = Math.min(R - 1, Math.floor((y * R) / hPx));
  while (r > 0 && y < partitionEdge(r, hPx, R)) r -= 1;
  while (r < R - 1 && y >= partitionEdge(r + 1, hPx, R)) r += 1;
  const c = rowLength(spec, r);
  let i = Math.min(c - 1, Math.floor((x * c) / wPx));
  while (i > 0 && x < partitionEdge(i, wPx, c)) i -= 1;
  while (i < c - 1 && x >= partitionEdge(i + 1, wPx, c)) i += 1;
  return rowStart(spec, r) + i;
}

/**
 * Keyboard neighbour: ←/→ step the index, ↑/↓ move to the adjacent row at the same
 * relative x, `s(r±1) + floor((i − s(r) + 0.5)·c(r±1)/c(r))`. Returns `i` at the edges.
 */
export function neighbor(spec, i, dx, dy) {
  if (dx !== 0) {
    const j = i + Math.sign(dx);
    return j >= 0 && j < spec.n ? j : i;
  }
  if (dy === 0) return i;
  const r = rowOf(spec, i);
  const q = r + Math.sign(dy);
  if (q < 0 || q >= spec.rows) return i;
  const c = rowLength(spec, r);
  const cq = rowLength(spec, q);
  return rowStart(spec, q) + Math.min(cq - 1, Math.floor(((i - rowStart(spec, r) + 0.5) * cq) / c));
}

// ---- bands ---------------------------------------------------------------------------

/** Id of the merged trailing band once there are more groups than the slab can show. */
export const OTHER = -1;

/**
 * Bands along the slab's long axis of `lengthPx` device px, proportional to `count` with a
 * minimum of `min(round(4·s), floor(L/G))` px; edges are cumulative rounded sums and the last
 * one is exactly the slab edge. More groups than `floor(L / round(4·s))` keep the largest
 * `G_max − 1` (in group order) and merge the rest into a trailing `OTHER` band that lists its
 * `members`. `groups` must be in band order; returns `[{ ...group, start, end }]`.
 */
export function bandLayout(groups, lengthPx, s = 1) {
  let live = groups.filter((g) => g.count > 0);
  if (live.length === 0 || !(lengthPx > 0)) return [];
  const unit = Math.max(1, Math.round(BAND_MIN_LENGTH * s));
  const gMax = Math.max(1, Math.floor(lengthPx / unit));
  if (live.length > gMax) {
    const keep = new Set(
      live
        .map((g, i) => ({ g, i }))
        .sort((a, b) => b.g.count - a.g.count || a.i - b.i)
        .slice(0, gMax - 1)
        .map((x) => x.g),
    );
    const rest = live.filter((g) => !keep.has(g));
    live = [...live.filter((g) => keep.has(g)), { id: OTHER, count: rest.reduce((n, g) => n + g.count, 0), members: rest.map((g) => g.id) }];
  }
  const min = Math.min(unit, Math.floor(lengthPx / live.length));
  const lengths = waterFill(
    live.map((g) => g.count),
    lengthPx,
    min,
  );
  const bands = [];
  let sum = 0;
  let start = 0;
  live.forEach((g, i) => {
    sum += lengths[i];
    const end = i === live.length - 1 ? lengthPx : Math.min(lengthPx, Math.max(start, Math.floor(sum + 0.5)));
    bands.push({ ...g, start, end });
    start = end;
  });
  return bands;
}

/** Lengths ∝ weights summing to `total`, none below `min` (repeated clamping). */
function waterFill(weights, total, min) {
  const clamped = weights.map(() => false);
  const out = weights.map(() => 0);
  for (;;) {
    let fixed = 0;
    let free = 0;
    weights.forEach((w, i) => {
      if (clamped[i]) fixed += min;
      else free += w;
    });
    const room = Math.max(0, total - fixed);
    let changed = false;
    weights.forEach((w, i) => {
      if (clamped[i]) {
        out[i] = min;
        return;
      }
      out[i] = free > 0 ? (room * w) / free : 0;
      if (out[i] < min) {
        clamped[i] = true;
        changed = true;
      }
    });
    if (!changed) return out;
  }
}

/** Band whose [start, end) holds `p` (bands sorted along the axis), or -1. O(log G). */
export function hitBand(bands, p) {
  let lo = 0;
  let hi = bands.length - 1;
  while (lo <= hi) {
    const mid = (lo + hi) >> 1;
    const b = bands[mid];
    if (p < b.start) hi = mid - 1;
    else if (p >= b.end) lo = mid + 1;
    else return mid;
  }
  return -1;
}

// ---- mosaic --------------------------------------------------------------------------

/**
 * Micro-mosaic geometry for `count` files in a band of w × h device px at scale `s`, filled
 * column-major (Landscape) or row-major (Portrait). The largest pitch that holds every file
 * (binary search from `floor(sqrt(w·h/count))` down to `max(2, round(2·s))`); past 2 px
 * capacity, `round(6·s)` squares (at most the band's thickness) that each stand for `k` consecutive files. A
 * Nominal pitch determines capacity. Balance slots across lines, then round shared edges
 * as fractions of the band, so the first and last cells reach the edges at every scale.
 */
export function mosaicGrid(wPx, hPx, count, s = 1, order = COL_MAJOR) {
  const w = Math.max(0, Math.floor(wPx));
  const h = Math.max(0, Math.floor(hPx));
  const [lMajor, lMinor] = order === COL_MAJOR ? [w, h] : [h, w];
  const pMin = Math.max(2, Math.round(MIN_CELL * s));
  const grid = { w, h, order, pitch: pMin, cell: pMin, gutter: 0, minor: 1, major: 0, k: 1, squares: 0, ox: 0, oy: 0 };
  if (!(count > 0) || w === 0 || h === 0) return grid;
  const fits = (p) => {
    const minor = Math.floor(lMinor / p);
    return minor > 0 && Math.ceil(count / minor) <= Math.floor(lMajor / p);
  };
  let pitch;
  let k = 1;
  if (fits(pMin)) {
    let lo = pMin;
    let hi = Math.max(pMin, Math.floor(Math.sqrt((w * h) / count)));
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (fits(mid)) lo = mid;
      else hi = mid - 1;
    }
    pitch = lo;
  } else {
    // A band thinner than the aggregate pitch (below the minimum window) shrinks the pitch to
    // the band so the layout stays total.
    pitch = Math.max(1, Math.min(Math.round(AGGREGATE_PITCH * s), lMinor, lMajor));
    const capacity = Math.max(1, Math.floor(lMinor / pitch)) * Math.max(1, Math.floor(lMajor / pitch));
    k = Math.ceil(count / capacity);
  }
  const minor = Math.max(1, Math.floor(lMinor / pitch));
  const squares = Math.ceil(count / k);
  const major = Math.ceil(squares / minor);
  const gutter = pitch >= 5 * s ? Math.max(1, Math.round(s)) : 0;
  return {
    ...grid,
    pitch,
    cell: pitch - gutter,
    gutter,
    minor,
    major,
    k,
    squares,
  };
}

/** The inverse of the rounded half-open intervals made by partitionEdge. */
function partitionIndex(value, length, count) {
  const i = Math.floor((value * count) / length);
  if (value < partitionEdge(i, length, count)) return i - 1;
  return i + Number(value >= partitionEdge(i + 1, length, count));
}

/** Square under band-local device px (dx, dy), or -1 outside the band. */
export function hitSquare(grid, dx, dy) {
  const { w, h, major, squares } = grid;
  if (!squares || dx < 0 || dy < 0 || dx >= w || dy >= h) return -1;
  const column = grid.order === COL_MAJOR;
  const line = column ? partitionIndex(dx, w, major) : partitionIndex(dy, h, major);
  const n = Math.floor(squares / major);
  const extra = squares % major;
  const slots = n + Number(line < extra);
  const slot = column ? partitionIndex(dy, h, slots) : partitionIndex(dx, w, slots);
  return line * n + Math.min(line, extra) + slot;
}

/** Band-local device-px rectangle of square `rank`. */
export function squareRect(grid, rank) {
  const { major, squares, w, h } = grid;
  const n = Math.floor(squares / major);
  const extra = squares % major;
  const split = extra * (n + 1);
  const slots = n + Number(rank < split);
  const line = rank < split ? Math.floor(rank / slots) : extra + Math.floor((rank - split) / n);
  const slot = rank - line * n - Math.min(line, extra);
  const column = grid.order === COL_MAJOR;
  const col = column ? line : slot;
  const row = column ? slot : line;
  const cols = column ? major : slots;
  const rows = column ? slots : major;
  const x = partitionEdge(col, w, cols);
  const y = partitionEdge(row, h, rows);
  return { x, y, w: partitionEdge(col + 1, w, cols) - x, h: partitionEdge(row + 1, h, rows) - y };
}

/**
 * Order of cells per band: `order[first + i]` is the i-th cell of a band. Cells are grouped by
 * group id in band order and stay in index order within a group (counting sort, O(N)).
 * Returns { order, groups: [{ id, first, count }] } with groups ascending by id.
 */
export function bandOrder(cells, count, groupOf) {
  const counts = new Uint32Array(256);
  for (let i = 0; i < count; i += 1) counts[groupOf(cells[i])] += 1;
  const starts = new Uint32Array(256);
  const groups = [];
  let acc = 0;
  for (let g = 0; g < 256; g += 1) {
    starts[g] = acc;
    if (counts[g] > 0) groups.push({ id: g, first: acc, count: counts[g] });
    acc += counts[g];
  }
  const order = new Uint32Array(count);
  const cursor = starts.slice();
  for (let i = 0; i < count; i += 1) {
    const g = groupOf(cells[i]);
    order[cursor[g]] = i;
    cursor[g] += 1;
  }
  return { order, groups };
}

// ---- IDLE title and dot field ---------------------------------------------------------

/**
 * Mask ellipse radii (logical px): the long axis gets 0.58 of its side and the short one 0.52,
 * blended over 0.8 ≤ w/h ≤ 1.25 and capped at 640 per axis. 920 × 336 → (533.6, 174.72).
 */
export function fieldRadii(w, h) {
  const a = Math.max(1e-3, aspectOf(w, h));
  const o = Math.min(1, Math.max(0, 0.5 + Math.log(a) / (2 * Math.log(1.25))));
  const spread = FIELD_LONG_AXIS - FIELD_SHORT_AXIS;
  return [
    Math.min(Math.max(0, w) * (FIELD_SHORT_AXIS + spread * o), FIELD_RADIUS_CAP),
    Math.min(Math.max(0, h) * (FIELD_LONG_AXIS - spread * o), FIELD_RADIUS_CAP),
  ];
}

/**
 * Window part of the IDLE title size: `clamp(4·round(11·(S/336)^0.3), 32, 56)`, which
 * changes only when `44·(S/336)^0.3` is at least 2.5 away from the current value.
 */
export function titleWindowSize(w, h, current = 0) {
  const S = Math.max(1, Math.min(w, h));
  const c = TITLE_REF * (S / 336) ** 0.3;
  if (current >= TITLE_MIN && Math.abs(c - current) < 2.5) return current;
  return Math.min(TITLE_MAX, Math.max(TITLE_MIN, 4 * Math.round(c / 4)));
}

/**
 * IDLE title size in px: `T_win + 16·(t − 1)`, stepped down by 4 while the wider of
 * "Lighter"/"Release" (`widest(size)`) + 90 exceeds the slab width; 0 hides the title once even
 * 32 px fails. Returns `{ win, size }`; keep `win` for the next call's hysteresis.
 */
export function titlePx(w, h, t, currentWin, widest) {
  const win = titleWindowSize(w, h, currentWin);
  let size = win + 16 * (clampScale(t) - 1);
  while (size >= TITLE_MIN && widest(size) + 90 > w) size -= 4;
  return { win, size: size >= TITLE_MIN ? size : 0 };
}

/** Title offsets below the vertical centre of the window. */
export function titleBaselines(size) {
  const k = size / TITLE_REF;
  return { k, title: 6 * k, hint: 34 * k };
}

/** Develop halftone pitch for a tile, logical px: 6 at 920 × 336, up to 12 on large tiles. */
export function halftonePitch(tileW, tileH) {
  const side = Math.max(0, Math.min(tileW, tileH));
  return Math.min(12, Math.max(6, Math.round(6 * Math.sqrt(side / 300))));
}

/** Dot field pitch in device px: `max(2, round(14·s))`. */
export function fieldPitchPx(s) {
  return Math.max(2, Math.round(14 * s));
}

// ---- type and hairlines --------------------------------------------------------

/** Upper bound of the text scale t; the formulas clamp t to [1, 3]. */
export const TEXT_SCALE_MAX = 3;

function clampScale(t) {
  return Math.min(TEXT_SCALE_MAX, Math.max(1, t));
}

/** Token size at text scale t: `s + (t − 1)·min(s, 16)`, rounded to 0.5. */
export function textSize(base, t) {
  return Math.round(2 * (base + (clampScale(t) - 1) * Math.min(base, 16))) / 2;
}

/** Line box of a text size: `round(1.25·size)`. */
export function lineBox(size) {
  return Math.round(1.25 * size);
}

/** Hairline width in device px: 1 up to 150 %, 2 at 175-250 %, 3 at 300 %. */
export function hairlinePx(s) {
  return Math.max(1, Math.floor(s + 0.25));
}

/**
 * An audio tile's waveform, as lighter-ui's `draw_waveform` and tiles.wgsl lay it out:
 * one stroke every max(2, (w − 40)/256) px across w − 40, centred; half-height 0.36·h about the
 * middle, unless that reaches the tile's own label (`label` px at its bottom), when it centres in
 * the room above at 0.36 of that room. `x` and `mid` are tile-local; `mid` is still unsnapped.
 */
export function waveformLayout(w, h, label) {
  const span = w - 40;
  const pitch = Math.max(2, span / 256);
  const columns = Math.max(1, Math.floor(span / pitch));
  let mid = h / 2;
  let reach = h * 0.36;
  const clear = h - label;
  if (mid + reach > clear) {
    const room = Math.max(clear, 0);
    mid = room / 2;
    reach = Math.min(reach, room * 0.36);
  }
  return { x: (w - columns * pitch) / 2, pitch, columns, mid, reach };
}

// ---- labels ----------------------------------------------------------------------------
// Pure functions of measured widths, mirroring `lighter_ui::layout::labels`; the shared fixtures
// pin both. A roomier form than the shown one returns only with LABEL_SPARE px to spare.

/** Bottom baseline of slab labels above the edge: `20 + 2t` (22 at t = 1). */
export function labelBaseline(t) {
  return INSET + 2 * clampScale(t);
}

/** Gap from a bottom-line baseline to the line above: `round(1.2 × body size)` (18 at t = 1). */
export function secondLine(t) {
  return Math.round(1.2 * textSize(15, t));
}

/**
 * Tile heights the one- and two-line label blocks need: baseline, body cap and 10 px above, then
 * the second line (`{ line: 43, block: 61 }` at t = 1 with Inter's 0.727 cap height).
 */
export function labelBlockHeights(t, bodyCap) {
  const line = Math.round(labelBaseline(t) + bodyCap + 10);
  return { line, block: line + secondLine(t) };
}

/**
 * Full label forms for N ≤ 2 tiles, roomiest first:
 * 0 `name  before → after  −pct` on one line; 1 name over `before → after  −pct`;
 * 2 name over `after  −pct`; 3 as 2 with the name middle-truncated to 10 characters;
 * 4 `−pct` only; 5 (FULL_FORMS) hidden. `m` holds the tile `w`, `h` and measured widths: name,
 * name10 (`truncateMiddleChars(name, 10)`), sizes (`before → after`), after, pct, gap (two mono
 * spaces), plus `line` and `block` from `labelBlockHeights`. Returns the roomiest form from
 * `from` on that fits; hidden when `w < 40 + pct` or `h < line`.
 */
export const FULL_FORMS = 5;
export function fullLabelForm(m, current = null, from = 0) {
  if (m.w < 2 * INSET + m.pct || m.h < m.line) return FULL_FORMS;
  for (let f = from; f < FULL_FORMS; f += 1) {
    const spare = current !== null && current !== undefined && f < current ? LABEL_SPARE : 0;
    const room = m.w - 2 * INSET - spare;
    let fits;
    switch (f) {
      case 0:
        fits = m.name + m.gap + m.sizes + m.gap + m.pct <= room && m.h - spare >= m.line;
        break;
      case 1:
        fits = Math.max(m.name, m.sizes + m.gap + m.pct) <= room && m.h - spare >= m.block;
        break;
      case 2:
        fits = Math.max(m.name, m.after + m.gap + m.pct) <= room && m.h - spare >= m.block;
        break;
      case 3:
        fits = Math.max(m.name10, m.after + m.gap + m.pct) <= room && m.h - spare >= m.block;
        break;
      default:
        fits = m.pct <= room;
    }
    if (fits) return f;
  }
  return FULL_FORMS;
}

/** `fullLabelForm` that keeps clear of the chrome: a form whose ink `meets(form)` a zone hands over to the next that fits. */
export function fullLabelFormClear(m, current, meets) {
  let from = 0;
  for (;;) {
    const form = fullLabelForm(m, current, from);
    if (form === FULL_FORMS || !meets(form)) return form;
    from = form + 1;
  }
}

/**
 * Percent labels for 3-100 tiles: one decision per layout from the smallest tile (`smallestTile`),
 * shown when `w ≥ width("Error") + 12` and `h ≥ baseline + cap + 9`; `previous` is the current
 * decision (showing again needs 8 px to spare).
 */
export function percentLabelsFit(minW, minH, errorWidth, baseline, cap, previous = null) {
  const pad = previous === false ? LABEL_SPARE : 0;
  return minW >= errorWidth + 12 + pad && minH >= baseline + cap + 9 + pad;
}

/** The narrowest and the shortest of device-px `rects`, in logical px at scale `s`: `{ w, h }`. */
export function smallestTile(rects, s) {
  let w = Infinity;
  let h = Infinity;
  for (const r of rects) {
    w = Math.min(w, r.w);
    h = Math.min(h, r.h);
  }
  const k = Math.max(1e-3, s);
  return rects.length ? { w: w / k, h: h / k } : { w: 0, h: 0 };
}

/**
 * Band label forms: 0 L2 `{count} {Group}` over the second line when
 * `w ≥ max(90, max(title, second) + 40)` and `h ≥ baseline + secondGap + cap + 14`; 1 L1 one line
 * when `h ≥ 30` and `title  pct` fits `w − 40`; 2 (BAND_FORMS) hidden. `m`: `{ title, pct,
 * second, gap }` where `second` is the L2 second line (`−pct` on a band, `before → after  −pct`
 * on the slot) and `cap` the body cap height. Tries forms from `from` on.
 */
export const BAND_FORMS = 2;
export function bandLabelForm(w, h, m, baseline, secondGap, cap, previous = null, from = 0) {
  for (let f = from; f < BAND_FORMS; f += 1) {
    const pad = previous !== null && previous !== undefined && f < previous ? LABEL_SPARE : 0;
    const fits =
      f === 0
        ? w - pad >= Math.max(90, Math.max(m.title, m.second) + 2 * INSET) && h - pad >= baseline + secondGap + cap + 14
        : h - pad >= 30 && oneLineWidth(m) <= w - 2 * INSET - pad;
    if (fits) return f;
  }
  return BAND_FORMS;
}

/** `title  pct` on one line (the gap only before a percentage). */
function oneLineWidth(m) {
  return m.title + (m.pct > 0 ? m.gap + m.pct : 0);
}

/** `bandLabelForm` that keeps clear of the chrome: a form whose ink `meets(form)` a zone hands over to the next that fits. */
export function bandLabelFormClear(w, h, m, baseline, secondGap, cap, previous, meets) {
  let from = 0;
  for (;;) {
    const form = bandLabelForm(w, h, m, baseline, secondGap, cap, previous, from);
    if (form === BAND_FORMS || !meets(form)) return form;
    from = form + 1;
  }
}

/**
 * Form of the bottom-left slot's occupant in a w × h area. `m`: `{ title, sizes, pct,
 * gap }` (0 for an absent run; a message is a title alone). The band forms with the occupant's
 * own second line; when L2 does not fit, the `before → after` run drops (title over `−pct`,
 * counted as tighter than the full two lines, so the run returns only with 8 px to spare), then
 * L1, then hidden. A message is one body line while the area is `line` tall. `current` is
 * `{ form, short }` or null; `meets(form, short)` says whether that form's ink meets a chrome
 * zone. Returns `{ form, short }`.
 */
export function slotForm(w, h, m, baseline, secondGap, cap, line, current, meets) {
  if (m.sizes <= 0 && m.pct <= 0) {
    const fits = h >= line && m.title > 0 && !meets(0, false);
    return { form: fits ? 0 : BAND_FORMS, short: false };
  }
  const band = (short) => {
    const sizes = short ? 0 : m.sizes;
    const second = sizes + (sizes > 0 && m.pct > 0 ? m.gap : 0) + m.pct;
    return { title: m.title, pct: m.pct, second, gap: m.gap };
  };
  const prev = current ? (current.short ? Math.max(1, current.form) : current.form) : null;
  const full = bandLabelFormClear(w, h, band(false), baseline, secondGap, cap, prev, (f) => meets(f, false));
  if (full === 0 || m.sizes <= 0) return { form: full, short: false };
  const form = bandLabelFormClear(w, h, band(true), baseline, secondGap, cap, current ? current.form : null, (f) => meets(f, true));
  return { form, short: true };
}

/**
 * Chrome zones no label ink may enter, slab-local logical px: the dots (0, 0, 86, 45),
 * 102 wide in touch posture, and the gear (W − 48, 0, 48, 45); extra boxes (the mirror's
 * Download button, Page-mode targets) are appended by the caller.
 */
export function chromeZones(w, touch = false) {
  return [
    { x: 0, y: 0, w: touch ? 102 : 86, h: 45 },
    { x: w - 48, y: 0, w: 48, h: 45 },
  ];
}

export function intersects(a, b) {
  return a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h;
}
