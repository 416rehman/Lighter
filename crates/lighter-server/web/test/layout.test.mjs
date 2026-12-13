import { test } from 'node:test';
import assert from 'node:assert/strict';

import {
  DUAL,
  GRID,
  IDLE,
  MOSAIC,
  ROW,
  SINGLE,
  LANDSCAPE,
  PORTRAIT,
  COL_MAJOR,
  ROW_MAJOR,
  OTHER,
  TILE_LIMIT,
  bandLayout,
  bandLabelForm,
  bandOrder,
  fieldRadii,
  fullLabelForm,
  fullLabelFormClear,
  labelBlockHeights,
  slotForm,
  smallestTile,
  gridSpec,
  hairlinePx,
  halftonePitch,
  hitBand,
  hitSquare,
  hitTile,
  layoutMemory,
  lineBox,
  mosaicGrid,
  neighbor,
  nextOrientation,
  partitionEdge,
  percentLabelsFit,
  resolveLayout,
  rowLength,
  solveGrid,
  squareRect,
  tau,
  textSize,
  tierFor,
  tileRects,
  titlePx,
  titleWindowSize,
  titleBaselines,
  waveformLayout,
} from '../js/layout.js';
import { groupOf, pack } from '../js/cells.js';

const SCALES = [1, 1.25, 1.5, 1.75, 2, 2.5, 3];

/** Tiles per row, top to bottom, or 'compact'. */
function rowsFor(n, w, h, memory = layoutMemory()) {
  const r = resolveLayout(n, w, h, memory);
  if (r.compact) return 'compact';
  return Array.from({ length: r.spec.rows }, (_, i) => rowLength(r.spec, i));
}

/** `[12, 11]`, `[[25, 4]]` (25 × 4) and `[[3, 1], [2, 4]]` ([3], [2]×4) all expand to row lists. */
function expand(spec) {
  return spec.flatMap((x) => (Array.isArray(x) ? Array(x[1]).fill(x[0]) : [x]));
}

test('tiers follow spec §3.1', () => {
  assert.equal(tierFor(0), IDLE);
  assert.equal(tierFor(1), SINGLE);
  assert.equal(tierFor(2), DUAL);
  assert.equal(tierFor(3), ROW);
  assert.equal(tierFor(10), ROW);
  assert.equal(tierFor(11), GRID);
  assert.equal(tierFor(100), GRID);
  assert.equal(tierFor(101), MOSAIC);
  assert.equal(tierFor(1_000_000), MOSAIC);
});

test('orientation turns with hysteresis at 1.15', () => {
  assert.equal(nextOrientation(null, 920, 336), LANDSCAPE);
  assert.equal(nextOrientation(null, 600, 600), LANDSCAPE, 'a square starts landscape');
  assert.equal(nextOrientation(null, 599, 600), PORTRAIT);
  assert.equal(nextOrientation(LANDSCAPE, 880, 1000), LANDSCAPE, 'a = 0.88 stays landscape');
  assert.equal(nextOrientation(LANDSCAPE, 860, 1000), PORTRAIT);
  assert.equal(nextOrientation(PORTRAIT, 1140, 1000), PORTRAIT, 'a = 1.14 stays portrait');
  assert.equal(nextOrientation(PORTRAIT, 1160, 1000), LANDSCAPE);
  assert.equal(nextOrientation(null, 0, 0), LANDSCAPE, 'degenerate sizes stay total');
});

test('the target tile aspect is 0.46 at the fixed point, 1 in a square, transposed in portrait', () => {
  assert.ok(Math.abs(tau(920 / 336) - 0.46) < 1e-12);
  assert.equal(tau(1), 1);
  for (const a of [0.3, 0.6, 1.7, 3.2, 9]) assert.ok(Math.abs(tau(1 / a) - 1 / tau(a)) < 1e-12);
});

// Expected grids across common window sizes and file counts.
const GRIDS = [
  [[920, 336], { 2: [2], 3: [3], 4: [4], 5: [5], 6: [6], 7: [7], 8: [8], 9: [9], 10: [10], 11: [11], 13: [7, 6], 23: [12, 11], 24: [12, 12], 25: [13, 12], 37: [13, 12, 12], 50: [17, 17, 16], 64: [22, 21, 21], 99: [25, 25, 25, 24], 100: [[25, 4]] }],
  [[560, 220], { 10: [10], 11: [6, 5], 24: [12, 12], 64: [[16, 4]], 100: [[20, 5]] }],
  [[360, 200], { 5: [5], 6: [3, 3], 10: [5, 5], 24: [[8, 3]], 64: [[13, 4], 12], 100: [15, 15, 14, 14, 14, 14, 14] }],
  [[360, 640], { 3: [[1, 3]], 6: [[2, 3]], 10: [[2, 5]], 11: [3, [2, 4]], 24: [[3, 8]], 64: [[5, 12], 4], 100: [[6, 15], [5, 2]] }],
  [[560, 1000], { 3: [[1, 3]], 6: [[2, 3]], 10: [[2, 5]], 11: [3, [2, 4]], 24: [[3, 8]], 64: [[5, 12], 4], 100: [[6, 15], [5, 2]] }],
  [[420, 900], { 6: [[1, 6]], 10: [[2, 5]], 11: [[2, 4], [1, 3]], 13: [[2, 6], 1], 24: [[3, 8]], 64: [[4, 16]], 100: [[5, 20]] }],
  [[390, 844], { 6: [[1, 6]], 10: [[2, 5]], 11: [[2, 4], [1, 3]], 13: [[2, 6], 1], 24: [[3, 8]], 64: [[4, 16]], 100: [[5, 20]] }],
  [[400, 900], { 2: [1, 1], 5: [[1, 5]], 8: [[1, 8]], 10: [[2, 5]], 24: [[2, 12]], 64: [[4, 16]], 100: [[5, 20]] }],
  [[336, 920], { 10: [[1, 10]], 24: [[2, 12]] }],
  [[600, 600], { 2: [2], 3: [2, 1], 4: [2, 2], 9: [[3, 3]], 25: [[5, 5]], 100: [[10, 10]] }],
  [[800, 800], { 2: [2], 3: [2, 1], 5: [3, 2], 10: [4, 3, 3], 11: [4, 4, 3], 24: [[5, 4], 4], 64: [[8, 8]], 100: [[10, 10]] }],
  [[427, 672], { 5: [2, 2, 1], 10: [[2, 5]], 24: [[3, 8]], 100: [[7, 10], [6, 5]] }],
  ...[[1280, 720], [1920, 1040], [1920, 1080], [2560, 1440]].map((size) => [size, { 3: [3], 5: [5], 6: [3, 3], 10: [5, 5], 11: [6, 5], 24: [[8, 3]], 64: [[13, 4], 12], 100: [[17, 4], [16, 2]] }]),
  [[3440, 1440], { 6: [6], 10: [5, 5], 11: [6, 5], 24: [12, 12], 64: [[16, 4]], 100: [[20, 5]] }],
  [[7680, 2160], { 10: [10], 13: [13], 24: [12, 12], 64: [22, 21, 21], 100: [34, 33, 33] }],
  [[844, 390], { 6: [6], 10: [5, 5], 24: [[8, 3]], 64: [[16, 4]], 100: [[20, 5]] }],
  [[1024, 1366], { 4: [2, 2], 5: [2, 2, 1], 11: [[3, 3], 2], 24: [[4, 6]], 64: [[7, 4], [6, 6]], 100: [[8, 9], [7, 4]] }],
  [[1600, 200], { 24: [24], 100: [50, 50] }],
  [[2560, 360], { 24: [24], 100: [50, 50] }],
];

test('§10.13 expected grids', () => {
  for (const [[w, h], table] of GRIDS) {
    for (const [n, spec] of Object.entries(table)) {
      assert.deepEqual(rowsFor(Number(n), w, h), expand(spec), `${w}×${h} N=${n}`);
    }
  }
});

test('every N ≤ 100 has a feasible grid at 360 × 200; 200 × 120 falls back to the compact mosaic', () => {
  for (let n = 1; n <= TILE_LIMIT; n += 1) assert.notEqual(rowsFor(n, 360, 200), 'compact', `N=${n}`);
  let compact = 0;
  for (let n = 3; n <= TILE_LIMIT; n += 1) {
    const rows = rowsFor(n, 200, 120);
    if (rows === 'compact') {
      compact += 1;
      assert.equal(solveGrid(n, 200, 120, LANDSCAPE), null, `N=${n} compact only without a feasible R`);
    }
  }
  assert.ok(compact > 0);
});

test('rows differ by at most one, short rows last, and no row is ever widened', () => {
  for (const [w, h] of [[920, 336], [360, 200], [360, 640], [800, 800], [1024, 1366], [7680, 2160], [1600, 200]]) {
    for (let n = 1; n <= TILE_LIMIT; n += 1) {
      const rows = rowsFor(n, w, h);
      if (rows === 'compact') continue;
      assert.equal(rows.reduce((a, b) => a + b, 0), n);
      assert.ok(Math.max(...rows) - Math.min(...rows) <= 1, `${w}×${h} N=${n}`);
      for (let i = 1; i < rows.length; i += 1) assert.ok(rows[i] <= rows[i - 1], `short rows last ${w}×${h} N=${n}`);
    }
  }
});

test('N = 2 follows the orientation', () => {
  assert.deepEqual(rowsFor(2, 920, 336), [2]);
  assert.deepEqual(rowsFor(2, 336, 920), [1, 1]);
  const memory = layoutMemory();
  rowsFor(2, 1000, 1000, memory); // first layout: landscape
  assert.deepEqual(rowsFor(2, 900, 1000, memory), [2], 'a = 0.9 is still landscape');
  assert.deepEqual(rowsFor(2, 860, 1000, memory), [1, 1]);
});

function assertCover(rects, wPx, hPx, label) {
  const grid = new Uint8Array(wPx * hPx);
  for (const r of rects) {
    for (const v of [r.x, r.y, r.w, r.h]) assert.ok(Number.isInteger(v) && v >= 0, `${label}: integer px`);
    for (let y = r.y; y < r.y + r.h; y += 1) for (let x = r.x; x < r.x + r.w; x += 1) grid[y * wPx + x] += 1;
  }
  for (let i = 0; i < grid.length; i += 1) if (grid[i] !== 1) assert.fail(`${label}: pixel ${i % wPx},${Math.floor(i / wPx)} covered ${grid[i]}×`);
}

test('tiles cover the slab exactly at every scale, with O(1) hit testing', () => {
  for (const [w, h] of [[920, 336], [360, 200], [427, 672], [800, 800]]) {
    for (const s of SCALES) {
      const wPx = Math.round(w * s);
      const hPx = Math.round(h * s);
      for (const n of [1, 2, 3, 5, 10, 11, 13, 24, 37, 64, 99, 100]) {
        const r = resolveLayout(n, w, h, layoutMemory());
        if (r.compact) continue;
        const rects = tileRects(r.spec, wPx, hPx);
        assert.equal(rects.length, n);
        assertCover(rects, wPx, hPx, `${w}×${h}@${s} N=${n}`);
        for (let k = 0; k < 97; k += 1) {
          const x = (k * 7919) % wPx;
          const y = (k * 104729) % hPx;
          const brute = rects.findIndex((q) => x >= q.x && x < q.x + q.w && y >= q.y && y < q.y + q.h);
          assert.equal(hitTile(r.spec, wPx, hPx, x, y), brute, `hit ${x},${y} ${w}×${h}@${s} N=${n}`);
        }
        assert.equal(hitTile(r.spec, wPx, hPx, -1, 0), -1);
        assert.equal(hitTile(r.spec, wPx, hPx, wPx, 0), -1);
      }
    }
  }
});

test('edges are floor(i·L/n + 0.5), shared edges bit-identical', () => {
  assert.equal(partitionEdge(1, 921, 2), 461);
  assert.equal(partitionEdge(1, 920, 3), 307);
  assert.equal(partitionEdge(2, 920, 3), 613);
  for (let L = 1; L < 300; L += 7) for (let n = 1; n < 40; n += 3) for (let i = 0; i <= n; i += 1) assert.equal(partitionEdge(i, L, n), Math.floor((i * L) / n + 0.5));
  const rects = tileRects(gridSpec(24, 2), 920, 336);
  assert.equal(rects[0].x + rects[0].w, rects[1].x);
  assert.equal(rects[0].y + rects[0].h, rects[12].y);
});

test('layout stays total below the minimum', () => {
  for (const [w, h] of [[1, 1], [40, 1900], [1900, 40], [200, 120], [7680, 4320]]) {
    for (const s of [1, 1.25, 1.5, 1.75, 2, 2.25, 2.5, 3]) {
      const wPx = Math.max(1, Math.round(w * s));
      const hPx = Math.max(1, Math.round(h * s));
      for (const n of [1, 2, 3, 10, 24, 100]) {
        const r = resolveLayout(n, w, h, layoutMemory());
        if (r.compact) {
          const g = mosaicGrid(wPx, hPx, n, s, r.orientation === LANDSCAPE ? COL_MAJOR : ROW_MAJOR);
          assert.ok(g.squares >= 1 && g.squares * g.k >= n && Number.isInteger(g.pitch) && g.pitch >= 1 && g.pitch <= Math.max(1, Math.min(wPx, hPx)), `compact ${w}×${h}@${s} N=${n}`);
          continue;
        }
        const rects = tileRects(r.spec, wPx, hPx);
        assert.equal(rects.length, n);
        for (const q of rects) assert.ok([q.x, q.y, q.w, q.h].every((v) => Number.isInteger(v) && v >= 0));
        if (wPx * hPx <= 4e6) assertCover(rects, wPx, hPx, `${w}×${h}@${s} N=${n}`);
      }
      for (const count of [101, 10_000, 1_000_000]) {
        const g = mosaicGrid(wPx, hPx, count, s, COL_MAJOR);
        assert.ok(g.squares >= 1 && g.k >= 1 && g.squares * g.k >= count && Number.isFinite(g.ox), `mosaic ${w}×${h}@${s}`);
      }
    }
  }
});

test('any resize path that ends at 920 × 336 with 24 files gives [12, 12]', () => {
  let seed = 7;
  const rand = () => {
    seed = (seed * 1103515245 + 12345) % 2147483648;
    return seed / 2147483648;
  };
  for (let path = 0; path < 200; path += 1) {
    const memory = layoutMemory();
    for (let step = 0; step < 12; step += 1) rowsFor(24, 200 + rand() * 3000, 120 + rand() * 2000, memory);
    assert.deepEqual(rowsFor(24, 920, 336, memory), [12, 12], `path ${path}`);
  }
});

test('alternating ±2 px for 12 steps changes nothing, across the 24 px feasibility edge too', () => {
  // Remembered rows survive down to 20 px tiles and only a grid with 28 px tiles
  // displaces them, so a jitter that straddles the fresh-layout minimum keeps its layout.
  const widest = (size) => 3.56 * size;
  for (let w0 = 362; w0 <= 2600; w0 += 37) {
    for (let h0 = 202; h0 <= 1500; h0 += 53) {
      for (const n of [3, 7, 11, 24, 64, 65, 100]) {
        for (const [dw, dh] of [[2, 0], [0, 2], [2, -2]]) {
          const memory = layoutMemory();
          const first = `${rowsFor(n, w0, h0, memory)}|${memory.orientation}|${titlePx(w0, h0, 1, 0, widest).win}`;
          let win = titlePx(w0, h0, 1, 0, widest).win;
          for (let step = 1; step <= 12; step += 1) {
            const d = step % 2 === 1 ? 1 : -1;
            const rows = rowsFor(n, w0 + d * dw, h0 + d * dh, memory);
            win = titlePx(w0 + d * dw, h0 + d * dh, 1, win, widest).win;
            assert.equal(`${rows}|${memory.orientation}|${win}`, first, `${w0}×${h0} N=${n} (${dw}, ${dh}) step ${step}`);
          }
        }
      }
    }
  }
});

test('remembered rows survive to 20 px tiles; only a 28 px grid displaces them', () => {
  // 10 files in one row at 250 × 80: 25 px tiles. Shrinking keeps [10] down to 20 px tiles.
  const memory = layoutMemory();
  assert.deepEqual(rowsFor(10, 250, 80, memory), [10]);
  for (const w of [248, 230, 200]) assert.deepEqual(rowsFor(10, w, 80, memory), [10], `${w}`);
  assert.notDeepEqual(rowsFor(10, 199, 80, memory), [10]);
  assert.notDeepEqual(rowsFor(10, 199, 80, layoutMemory()), [10], 'a fresh layout needs 24 px');
  assert.equal(solveGrid(4, 100, 60, LANDSCAPE).rows, 1);
  assert.equal(solveGrid(4, 100, 60, LANDSCAPE, 2).rows, 2, 'kept: the one-row grid has 25 px tiles, not 28');
  assert.equal(solveGrid(4, 112, 60, LANDSCAPE, 2).rows, 1, 'displaced by a 28 px grid that costs much less');
});

test('no flips at all when jittering ±2 px around common sizes', () => {
  const widest = (size) => 3.56 * size;
  const common = [[920, 336], [362, 202], [390, 844], [844, 390], [1024, 1366], [800, 800], [1280, 720], [427, 672], [2560, 360], [1920, 1080], [426, 216]];
  for (const [w0, h0] of common) {
    for (let n = 1; n <= 100; n += 1) {
      for (const [dw, dh] of [[2, -2], [2, 2]]) {
        const memory = layoutMemory();
        const start = rowsFor(n, w0, h0, memory);
        const orientation = memory.orientation;
        const title = titlePx(w0, h0, 1, 0, widest);
        for (let step = 1; step <= 12; step += 1) {
          const d = step % 2 === 1 ? 1 : -1;
          assert.deepEqual(rowsFor(n, w0 + d * dw, h0 + d * dh, memory), start, `${w0}×${h0} N=${n} step ${step}`);
          assert.equal(memory.orientation, orientation);
          assert.equal(titlePx(w0 + d * dw, h0 + d * dh, 1, title.win, widest).win, title.win);
        }
      }
    }
  }
});

test('the solver is symmetric under transposition (W, H) → (H, W), apart from tie-breaks', () => {
  for (const [w, h] of [[920, 336], [1280, 720], [560, 220], [3440, 1440], [1600, 200], [844, 390]]) {
    for (let n = 3; n <= 100; n += 1) {
      const a = solveGrid(n, w, h, LANDSCAPE);
      const b = solveGrid(n, h, w, PORTRAIT);
      if (!a || !b || a.short > 0 || b.short > 0) continue;
      // Full rows only: R rows of k at (W, H) are k columns of R at (H, W).
      assert.ok(Math.abs(a.cost - b.cost) < 1e-9 || (a.rows === b.k && a.k === b.rows), `${w}×${h} N=${n}`);
      if (Math.abs(a.cost - b.cost) < 1e-9) assert.deepEqual([a.rows, a.k], [b.k, b.rows], `${w}×${h} N=${n}`);
    }
  }
});

test('↑/↓ move to the adjacent row at the same relative x; ←/→ step the index', () => {
  const spec = gridSpec(11, 2); // [6, 5]
  assert.equal(neighbor(spec, 0, 1, 0), 1);
  assert.equal(neighbor(spec, 10, 1, 0), 10);
  assert.equal(neighbor(spec, 0, -1, 0), 0);
  assert.equal(neighbor(spec, 0, 0, 1), 6);
  assert.equal(neighbor(spec, 5, 0, 1), 10);
  assert.equal(neighbor(spec, 10, 0, 1), 10);
  assert.equal(neighbor(spec, 10, 0, -1), 5);
  assert.equal(neighbor(spec, 6, 0, -1), 0);
  const column = gridSpec(3, 3); // [1, 1, 1]
  assert.equal(neighbor(column, 0, 0, 1), 1);
  assert.equal(neighbor(column, 2, 0, 1), 2);
});

// ---- mosaic ----------------------------------------------------------------------------------

const MOSAIC_TABLE = [
  // w, h, files, scale, order → pitch, minor, major, k, gutter
  [920, 336, 101, 1, COL_MAJOR, { pitch: 54, minor: 6, major: 17, k: 1 }],
  [920, 336, 1000, 1, COL_MAJOR, { pitch: 17, minor: 19, major: 53, k: 1 }],
  [920, 336, 10_000, 1, COL_MAJOR, { pitch: 5, k: 1 }],
  [920, 336, 1_000_000, 1, COL_MAJOR, { pitch: 6, minor: 56, k: 117 }],
  [336, 920, 101, 1, ROW_MAJOR, { pitch: 54, minor: 6, major: 17, k: 1 }],
  [336, 920, 1000, 1, ROW_MAJOR, { pitch: 17, minor: 19, major: 53, k: 1 }],
  [336, 920, 10_000, 1, ROW_MAJOR, { pitch: 5, k: 1 }],
  [336, 920, 1_000_000, 1, ROW_MAJOR, { pitch: 6, minor: 56, k: 117 }],
  [360, 200, 1000, 1, COL_MAJOR, { pitch: 8 }],
  [360, 200, 1_000_000, 1, COL_MAJOR, { pitch: 6, k: 506 }],
  [420, 900, 101, 1, ROW_MAJOR, { pitch: 60, minor: 7, major: 15 }],
  [420, 900, 1_000_000, 1, ROW_MAJOR, { pitch: 6, minor: 70, k: 96 }],
  [1920, 1080, 1_000_000, 1, COL_MAJOR, { pitch: 6, k: 18 }],
  [3840, 2160, 1_000_000, 1.5, COL_MAJOR, { pitch: 9, gutter: 2, k: 10 }],
  [3440, 1440, 1_000_000, 1, COL_MAJOR, { pitch: 2, k: 1, gutter: 0 }],
  [7680, 2160, 1_000_000, 1, COL_MAJOR, { pitch: 4, k: 1 }],
];

test('§10.3 / §10.13 mosaic values in both fill orders', () => {
  for (const [w, h, count, s, order, want] of MOSAIC_TABLE) {
    const g = mosaicGrid(w, h, count, s, order);
    for (const [key, value] of Object.entries(want)) assert.equal(g[key], value, `${w}×${h} ${count} @${s} ${key}`);
    assert.equal(g.squares, Math.ceil(count / g.k));
    assert.ok(g.squares <= g.minor * g.major);
    assert.equal(g.gutter, g.pitch >= 5 * s ? Math.max(1, Math.round(s)) : 0);
  }
});

test('the mosaic at (W, H) and (H, W) is the same grid transposed', () => {
  for (const [w, h] of [[920, 336], [360, 200], [1280, 720], [2560, 360]]) {
    for (const count of [101, 777, 1000, 10_000, 250_000, 1_000_000]) {
      for (const s of [1, 1.5, 2]) {
        const a = mosaicGrid(w * s, h * s, count, s, COL_MAJOR);
        const b = mosaicGrid(h * s, w * s, count, s, ROW_MAJOR);
        for (const key of ['pitch', 'cell', 'gutter', 'minor', 'major', 'k', 'squares']) assert.equal(a[key], b[key], `${w}×${h} ${count} ${key}`);
        assert.deepEqual([a.ox, a.oy], [b.oy, b.ox]);
        for (const rank of [0, 1, a.minor, a.squares - 1]) {
          const ra = squareRect(a, rank);
          const rb = squareRect(b, rank);
          assert.deepEqual([ra.x, ra.y], [rb.y, rb.x]);
        }
      }
    }
  }
});

test('the pitch is the largest that holds every file', () => {
  for (const [w, h, count] of [[920, 336, 101], [920, 336, 5000], [700, 300, 2345], [360, 200, 1000], [1000, 4, 300]]) {
    const g = mosaicGrid(w, h, count, 1, COL_MAJOR);
    if (g.k > 1) continue;
    const next = g.pitch + 1;
    const minor = Math.floor(h / next);
    const fitsNext = minor > 0 && Math.ceil(count / minor) <= Math.floor(w / next);
    assert.equal(fitsNext && next <= Math.floor(Math.sqrt((w * h) / count)), false, `${w}×${h} ${count}`);
  }
});

test('square hit-testing inverts squareRect in both orders', () => {
  for (const order of [COL_MAJOR, ROW_MAJOR]) {
    const g = mosaicGrid(700, 300, 5000, 2, order);
    for (const s of [0, 1, g.minor, g.squares - 1, Math.floor(g.squares / 3)]) {
      const r = squareRect(g, s);
      assert.equal(hitSquare(g, r.x + r.w / 2, r.y + r.h / 2), s);
    }
    assert.equal(hitSquare(g, -1, 0), -1);
    assert.equal(hitSquare(g, g.w, 0), -1);
    const a = squareRect(g, 0);
    const b = squareRect(g, 1);
    if (order === COL_MAJOR) assert.deepEqual([b.x - a.x, b.y - a.y], [0, a.h], 'column-major: the second square sits below');
    else assert.deepEqual([b.x - a.x, b.y - a.y], [a.w, 0], 'row-major: the second square sits to the right');
  }
});

test('balanced cells reach all four band edges and hit the same file everywhere', () => {
  for (const order of [COL_MAJOR, ROW_MAJOR]) {
    for (const count of [1, 101, 120, 127, 500, 1_000_000]) {
      const g = mosaicGrid(920, 336, count, 1, order);
      let area = 0;
      for (let rank = 0; rank < g.squares; rank += 1) {
        const { x, y, w, h } = squareRect(g, rank);
        assert.ok(w > 0 && h > 0);
        assert.equal(hitSquare(g, x, y), rank);
        assert.equal(hitSquare(g, x + w - 0.01, y + h - 0.01), rank);
        area += w * h;
      }
      assert.equal(area, g.w * g.h);
    }
  }
});

// ---- bands -----------------------------------------------------------------------------------

test('bands are proportional, at least min(round(4·s), L/G) px, with cumulative rounded edges', () => {
  const bands = bandLayout([{ id: 0, count: 500 }, { id: 1, count: 100 }], 920, 1);
  assert.deepEqual(bands.map((b) => [b.start, b.end]), [[0, 767], [767, 920]]);
  const tiny = bandLayout([{ id: 0, count: 1_000_000 }, { id: 1, count: 1 }, { id: 2, count: 2 }, { id: 3, count: 0 }], 1840, 2);
  assert.equal(tiny.length, 3, 'empty groups get no band');
  assert.ok(tiny[1].end - tiny[1].start >= 8 && tiny[2].end - tiny[2].start >= 8, 'round(4·2) = 8 px');
  assert.equal(tiny.at(-1).end, 1840);
  for (let i = 1; i < tiny.length; i += 1) assert.equal(tiny[i].start, tiny[i - 1].end);
  assert.equal(hitBand(tiny, 0), 0);
  assert.equal(hitBand(tiny, 1839), 2);
  assert.equal(hitBand(tiny, tiny[1].start), 1);
  assert.equal(hitBand(tiny, 1840), -1);
});

test('more groups than the axis holds merge into a trailing Other band', () => {
  const groups = Array.from({ length: 100 }, (_, i) => ({ id: i, count: 1000 + ((i * 37) % 100) }));
  const bands = bandLayout(groups, 360, 1);
  assert.equal(bands.length, 90, 'G_max = floor(360 / 4)');
  const other = bands.at(-1);
  assert.equal(other.id, OTHER);
  assert.equal(other.members.length, 11);
  assert.equal(other.count, other.members.reduce((n, id) => n + groups[id].count, 0));
  const kept = bands.slice(0, -1);
  for (let i = 1; i < kept.length; i += 1) assert.ok(kept[i].id > kept[i - 1].id, 'kept bands stay in group order');
  const smallestKept = Math.min(...kept.map((b) => b.count));
  for (const id of other.members) assert.ok(groups[id].count <= smallestKept, 'the largest groups keep their bands');
  for (const b of bands) assert.ok(b.end - b.start >= 4);
  assert.equal(bands.at(-1).end, 360);
});

test('band order groups cells and keeps index order within a group', () => {
  const cells = Uint32Array.from([1, 0, 1, 4, 0, 1].map((group) => pack({ group })));
  const { order, groups } = bandOrder(cells, cells.length, groupOf);
  assert.deepEqual([...order], [1, 4, 0, 2, 5, 3]);
  assert.deepEqual(groups, [
    { id: 0, first: 0, count: 2 },
    { id: 1, first: 2, count: 3 },
    { id: 4, first: 5, count: 1 },
  ]);
});

// ---- title, field, type ------------------------------------------------------------------------

test('field radii turn with the slab and cap at 640', () => {
  const [rx, ry] = fieldRadii(920, 336);
  assert.ok(Math.abs(rx - 533.6) < 1e-9 && Math.abs(ry - 174.72) < 1e-9);
  const [px, py] = fieldRadii(336, 920);
  assert.ok(Math.abs(px - 174.72) < 1e-9 && Math.abs(py - 533.6) < 1e-9, 'portrait is render 01 turned');
  const [sx, sy] = fieldRadii(600, 600);
  assert.ok(Math.abs(sx - 330) < 1e-9 && Math.abs(sy - 330) < 1e-9, 'a square gets a circle of 0.55 × side');
  assert.deepEqual(fieldRadii(3840, 2160), [640, 640]);
});

test('IDLE title: 44 at the fixed point, steps at S 142 / 206 / 288 / 390 / 515 / 665, hysteresis 2.5', () => {
  assert.equal(titleWindowSize(920, 336), 44);
  assert.equal(titleWindowSize(920, 200), 36);
  assert.equal(titleWindowSize(920, 420), 48);
  assert.equal(titleWindowSize(920, 600), 52);
  assert.equal(titleWindowSize(1920, 1080), 56);
  // Steps of the quantiser itself (no memory).
  assert.equal(titleWindowSize(2000, 141), 32);
  assert.equal(titleWindowSize(2000, 143), 36);
  assert.equal(titleWindowSize(2000, 205), 36);
  assert.equal(titleWindowSize(2000, 207), 40);
  assert.equal(titleWindowSize(2000, 287), 40);
  assert.equal(titleWindowSize(2000, 289), 44);
  assert.equal(titleWindowSize(2000, 389), 44);
  assert.equal(titleWindowSize(2000, 391), 48);
  assert.equal(titleWindowSize(2000, 514), 48);
  assert.equal(titleWindowSize(2000, 516), 52);
  assert.equal(titleWindowSize(2000, 664), 52);
  assert.equal(titleWindowSize(2000, 666), 56);
  // With memory, 44 holds until 44·(S/336)^0.3 is 2.5 away (46.5 at S ≈ 404).
  assert.equal(titleWindowSize(2000, 395, 44), 44);
  assert.equal(titleWindowSize(2000, 410, 44), 48);
  assert.equal(titleWindowSize(2000, 385, 48), 48);
  assert.equal(titleWindowSize(2000, 370, 48), 44);
  const widest = (size) => 3.56 * size;
  assert.deepEqual(titlePx(920, 336, 1, 0, widest), { win: 44, size: 44 });
  assert.deepEqual(titlePx(920, 336, 1.5, 44, widest), { win: 44, size: 52 });
  // Width check: 'Release' at 44 is about 157 px; 157 + 90 > 240 steps down.
  assert.equal(titlePx(240, 336, 1, 0, widest).size, 40);
  assert.equal(titlePx(150, 336, 1, 0, widest).size, 0, 'hidden once 32 fails');
  const { k, title, hint } = titleBaselines(44);
  assert.deepEqual([k, title, hint], [1, 6, 34]);
});

test('type sizes, line boxes, hairlines and the halftone pitch', () => {
  assert.deepEqual([11, 14, 15, 16].map((s) => textSize(s, 1)), [11, 14, 15, 16]);
  assert.deepEqual([11, 14, 15, 16].map((s) => textSize(s, 1.5)), [16.5, 21, 22.5, 24]);
  // Round text sizes to the nearest half pixel.
  assert.deepEqual([11, 14, 15, 16].map((s) => textSize(s, 2.25)), [25, 31.5, 34, 36]);
  assert.equal(textSize(44, 1.5), 52);
  assert.deepEqual([11, 14, 15, 16].map(lineBox), [14, 18, 19, 20]);
  assert.deepEqual([1, 1.25, 1.5, 1.75, 2, 2.25, 2.5, 3].map(hairlinePx), [1, 1, 1, 2, 2, 2, 2, 3]);
  assert.equal(halftonePitch(92, 336), 6, '920 × 336 slices');
  assert.equal(halftonePitch(1920, 1080), 11, 'a full-HD single tile');
  assert.equal(halftonePitch(4000, 4000), 12);
});

// ---- labels ------------------------------------------------------------------------------------

test('label forms: tighter at once, roomier only with 8 px to spare', () => {
  const { line, block } = labelBlockHeights(1, 10.9);
  assert.deepEqual({ line, block }, { line: 43, block: 61 });
  const m = { w: 452, h: 336, name: 200, gap: 17, sizes: 150, after: 60, pct: 40, name10: 80, line, block };
  // Form 0 needs 200 + 17 + 150 + 17 + 40 = 424 ≤ w − 40.
  assert.equal(fullLabelForm({ ...m, w: 464 }, null), 0);
  assert.equal(fullLabelForm({ ...m, w: 463 }, null), 1);
  assert.equal(fullLabelForm({ ...m, w: 470 }, 1), 1, 'form 0 fits by 6 px only');
  assert.equal(fullLabelForm({ ...m, w: 472 }, 1), 0, 'form 0 fits by 8 px');
  assert.equal(fullLabelForm({ ...m, w: 464 }, 0), 0, 'the current form stays while it fits');
  assert.equal(fullLabelForm({ ...m, w: 464 }, null, 1), 1, 'a start form skips the roomier ones');
  assert.equal(fullLabelFormClear({ ...m, w: 464 }, null, (f) => f <= 2), 3, 'chrome hands over to the next form that fits');
  assert.equal(fullLabelFormClear({ ...m, w: 464 }, null, () => true), 5, 'then hides');
});

test('percent labels: one decision per layout from the smallest tile, with hysteresis', () => {
  // `Error` at 14 px mono is 42 px; baseline 22, cap 10.
  assert.equal(percentLabelsFit(76, 168, 42, 22, 10, null), true);
  assert.equal(percentLabelsFit(53, 168, 42, 22, 10, null), false);
  assert.equal(percentLabelsFit(58, 168, 42, 22, 10, false), false, 'needs 8 px to spare to come back');
  assert.equal(percentLabelsFit(62, 168, 42, 22, 10, false), true);
  assert.equal(percentLabelsFit(54, 168, 42, 22, 10, true), true);
  assert.equal(percentLabelsFit(76, 40, 42, 22, 10, null), false, 'rows lower than 22 + cap + 9');
  // 11 tiles at 1.5×: the narrowest and shortest of the snapped px tiles, in logical px.
  const rects = [{ w: 83, h: 100 }, { w: 82, h: 101 }, { w: 84, h: 99 }];
  assert.deepEqual(smallestTile(rects, 1.5), { w: 82 / 1.5, h: 99 / 1.5 });
});

test('full, band and slot label forms', () => {
  const { line, block } = labelBlockHeights(1, 10.9);
  const m = { w: 920, h: 336, name: 200, gap: 17, sizes: 150, after: 60, pct: 40, name10: 80, line, block };
  assert.equal(fullLabelForm(m, null), 0);
  assert.equal(fullLabelForm({ ...m, w: 460 }, null), 1);
  assert.equal(fullLabelForm({ ...m, w: 300 }, null), 1);
  assert.equal(fullLabelForm({ ...m, w: 220 }, null), 3);
  assert.equal(fullLabelForm({ ...m, w: 150 }, null), 4);
  assert.equal(fullLabelForm({ ...m, w: 70 }, null), 5);
  assert.equal(fullLabelForm({ ...m, h: 60 }, null), 0, 'one line needs 43');
  assert.equal(fullLabelForm({ ...m, w: 460, h: 60 }, null), 4, 'two lines need the 61 block');
  assert.equal(fullLabelForm({ ...m, h: 42 }, null), 5);
  // Band: title 100, `−42%` 40; L2 needs h ≥ 22 + 18 + 10.9 + 14.
  const band = { title: 100, pct: 40, second: 40, gap: 17 };
  assert.equal(bandLabelForm(200, 336, band, 22, 18, 10.9, null), 0);
  assert.equal(bandLabelForm(200, 336, { ...band, second: 190 }, 22, 18, 10.9, null), 1, 'a wide second line rules L2 out');
  assert.equal(bandLabelForm(120, 336, band, 22, 18, 10.9, null), 2);
  assert.equal(bandLabelForm(920, 50, band, 22, 18, 10.9, null), 1);
  assert.equal(bandLabelForm(920, 20, band, 22, 18, 10.9, null), 2);
  // Slot: `before → after  −pct` drops to `−pct` before the pair goes to one line.
  const slot = { title: 120, sizes: 150, pct: 40, gap: 17 };
  const never = () => false;
  assert.deepEqual(slotForm(920, 336, slot, 22, 18, 10.9, 43, null, never), { form: 0, short: false });
  assert.deepEqual(slotForm(220, 336, slot, 22, 18, 10.9, 43, null, never), { form: 0, short: true });
  // The full pair needs max(120, 150 + 17 + 40) + 40 = 247.
  assert.deepEqual(slotForm(247, 336, slot, 22, 18, 10.9, 43, null, never), { form: 0, short: false });
  assert.deepEqual(slotForm(250, 336, slot, 22, 18, 10.9, 43, { form: 0, short: true }, never), { form: 0, short: true }, 'the run returns with 8 px to spare');
  assert.deepEqual(slotForm(255, 336, slot, 22, 18, 10.9, 43, { form: 0, short: true }, never), { form: 0, short: false });
  assert.deepEqual(slotForm(920, 336, { ...slot, sizes: 0, pct: 0 }, 22, 18, 10.9, 43, null, never), { form: 0, short: false }, 'a message is one line');
  assert.deepEqual(slotForm(920, 40, { ...slot, sizes: 0, pct: 0 }, 22, 18, 10.9, 43, null, never), { form: 2, short: false });
});

test('the waveform keeps 20 px sides, a 2 px minimum pitch and clear of its own label (§3.4)', () => {
  // 76 px tile: 36 px span at the 2 px floor, 18 strokes, centred.
  assert.deepEqual(waveformLayout(76, 336, 0), { x: 20, pitch: 2, columns: 18, mid: 168, reach: 0.36 * 336 });
  // 600 px: (600 − 40)/256 = 2.1875 px, 256 strokes, one per peak.
  const wide = waveformLayout(600, 336, 0);
  assert.equal(wide.columns, 256);
  assert.equal(wide.pitch, 560 / 256);
  assert.equal(wide.x, 20);
  // A 168 px row tile with a 37 px percent label: 84 + 60.5 reaches past 131, so the waveform
  // centres in those 131 px at 0.36 of them.
  const short = waveformLayout(76, 168, 37);
  assert.equal(short.mid, 65.5);
  assert.equal(short.reach, 131 * 0.36);
  assert.ok(short.mid + short.reach <= 168 - 37);
  // Room enough: the label does not move it.
  assert.deepEqual(waveformLayout(200, 400, 37).mid, 200);
  // A tile no taller than its label draws a flat line at its top rather than over the text.
  assert.deepEqual([waveformLayout(76, 30, 37).mid, waveformLayout(76, 30, 37).reach], [0, 0]);
});
