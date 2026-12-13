import { test } from 'node:test';
import assert from 'node:assert/strict';

import { Halftone, MosaicLayer, PreviewLevels, graded, halve, hash21, pack, vnoise } from '../js/render-2d.js';
import { halve as gpuHalve, isSoftwareAdapter } from '../js/render-gpu.js';
import { BandRecords, CLEAR_RGB, showActivity, T_ACTIVE, T_QUEUED, T_DONE, T_ERROR, T_OPTIMAL } from '../js/scene.js';
import { COL_MAJOR, ROW_MAJOR, mosaicGrid } from '../js/layout.js';
import { pack as packCell, ACTIVE, DONE, FINAL, ERROR_VALUE, QUEUED } from '../js/cells.js';

test('activity requires motion and a visible active tile at least 32 px in both dimensions', () => {
  // Activity is translucent over the existing surface, including a fully clear trailing edge.
  const pixels = new Uint32Array([pack(140, 147, 157, 0), pack(140, 147, 157, 83)]);
  assert.deepEqual([...new Uint8Array(pixels.buffer)], [140, 147, 157, 0, 140, 147, 157, 83]);
  assert.ok(showActivity(1, T_ACTIVE, 32, 32));
  for (const state of [T_QUEUED, T_DONE, T_ERROR, T_OPTIMAL]) {
    assert.equal(showActivity(1, state, 128, 64), false);
  }
  assert.equal(showActivity(0, T_ACTIVE, 128, 64), false);
  assert.equal(showActivity(1, T_ACTIVE, 31, 128), false);
  assert.equal(showActivity(1, T_ACTIVE, 128, 31), false);
});

// ---- integer hash ------------------------------------------

/** Reference implementation of the shader hash using 32 bit arithmetic. */
function hashReference(x, y) {
  const M = 0xffffffffn;
  const u = (v) => BigInt.asUintN(32, BigInt(v));
  let h = ((u(x) * 0x8da6b343n) & M) ^ ((u(y) * 0xd8163841n) & M);
  h = ((h ^ (h >> 16n)) * 0x7feb352dn) & M;
  h = ((h ^ (h >> 15n)) * 0x846ca68bn) & M;
  h ^= h >> 16n;
  return Number(h >> 8n) / 16777216;
}

test('the lattice hash is the §5.1 integer hash, bit for bit, negatives included', () => {
  for (let y = -40; y <= 40; y += 1) {
    for (let x = -40; x <= 40; x += 1) assert.equal(hash21(x, y), hashReference(x, y), `(${x}, ${y})`);
  }
  for (const [x, y] of [[2147483647, -2147483648], [123456, 654321], [-99999, 7]]) assert.equal(hash21(x, y), hashReference(x, y));
});

test('the lattice hash is uniform on [0, 1) and value noise interpolates it', () => {
  let sum = 0;
  const buckets = new Array(10).fill(0);
  const n = 200 * 200;
  for (let y = 0; y < 200; y += 1) {
    for (let x = 0; x < 200; x += 1) {
      const h = hash21(x, y);
      assert.ok(h >= 0 && h < 1);
      sum += h;
      buckets[Math.floor(h * 10)] += 1;
    }
  }
  assert.ok(Math.abs(sum / n - 0.5) < 0.01, `mean ${sum / n}`);
  for (const b of buckets) assert.ok(Math.abs(b / n - 0.1) < 0.01, `bucket share ${b / n}`);
  assert.equal(vnoise(3, -7), hash21(3, -7));
  assert.ok(Math.abs(vnoise(3.5, -7) - (hash21(3, -7) + hash21(4, -7)) / 2) < 1e-12);
});

// ---- preview levels ----------------------------------------------------------------------------

test('preview levels are built exactly as the WebGPU atlas builds its mips', () => {
  const width = 37;
  const height = 21;
  const luma = new Uint8Array(width * height).map((_, i) => (i * 37) & 255);
  assert.deepEqual(halve({ luma, width, height }), gpuHalve({ luma, width, height }));
  const p = new PreviewLevels(luma, width, height, 256);
  assert.equal(p.levels.length, 3);
  assert.deepEqual([p.levels[2].width, p.levels[2].height], [10, 6]);
  // At most two texels per device pixel: a 256-px crop on a 64 px tile reads level 1 at dpr 1.
  assert.equal(p.levelFor([0, 0, 1, 1], 64, 64, 1), 1);
  assert.equal(p.levelFor([0, 0, 1, 1], 64, 64, 2), 0);
  assert.equal(p.levelFor([0, 0, 1, 1], 16, 16, 1), 2);
  assert.equal(new PreviewLevels(luma, width, height, 64).levels.length, 1);
});

// ---- develop halftone --------------------------------------------------------------------------

const COMPARTMENT = [17, 17, 18];
const INK = [244, 244, 245];
const smooth = (a, b, x) => {
  const t = Math.min(1, Math.max(0, (x - a) / (b - a)));
  return t * t * (3 - 2 * t);
};
const channels = (p) => [p & 255, (p >>> 8) & 255, (p >>> 16) & 255];

/** tiles.wgsl `develop` per pixel (float colour, 0..255), with the same bilinear sampler. */
function developReference(d, i, j) {
  const P = Math.max(d.pitch, 1);
  const s = d.s;
  const lx = (d.ox + i + 0.5) / s - d.x;
  const ly = (d.oy + j + 0.5) / s - d.y;
  const frontY = d.h * (1 - d.front);
  const drift = (cx, cy) => {
    if (!d.motion) return [0, 0];
    const px = cx * 0.21 + d.time * 0.045;
    const py = cy * 0.21 + d.time * 0.031;
    const e = 0.35;
    const gx = vnoise(px + e, py) - vnoise(px - e, py);
    const gy = vnoise(px, py + e) - vnoise(px, py - e);
    return [(gy / (2 * e)) * 1.3, (-gx / (2 * e)) * 1.3];
  };
  const tap = (u, v) => {
    const l = d.preview.levels[d.level];
    const size = d.preview.edge >> d.level;
    const x = Math.min(l.width - 1, Math.max(0, u * size - 0.5));
    const y = Math.min(l.height - 1, Math.max(0, v * size - 0.5));
    const x0 = Math.floor(x);
    const y0 = Math.floor(y);
    const x1 = Math.min(l.width - 1, x0 + 1);
    const y1 = Math.min(l.height - 1, y0 + 1);
    const at = (a, b) => l.luma[b * l.width + a];
    const top = at(x0, y0) + (at(x1, y0) - at(x0, y0)) * (x - x0);
    const bottom = at(x0, y1) + (at(x1, y1) - at(x0, y1)) * (x - x0);
    return (top + (bottom - top) * (y - y0)) / 255;
  };
  const uv = (u01, v01) => [d.crop[0] + Math.min(1, Math.max(0, u01)) * d.crop[2], d.crop[1] + Math.min(1, Math.max(0, v01)) * d.crop[3]];
  // image_luma: one tap at a dot centre; image_box: four taps a quarter device pixel around l.
  const luma = (u01, v01) => (d.preview ? graded(tap(...uv(u01, v01)), d.veil) : 0.3);
  const imageBox = () => {
    if (!d.preview) return 0.3;
    const [u, v] = uv(lx / d.w, ly / d.h);
    const du = (d.crop[2] / (d.w * s)) * 0.25;
    const dv = (d.crop[3] / (d.h * s)) * 0.25;
    return graded((tap(u - du, v - dv) + tap(u + du, v - dv) + tap(u - du, v + dv) + tap(u + du, v + dv)) / 4, d.veil);
  };
  const cell = [Math.floor(lx / P), Math.floor(ly / P)];
  let best = 0;
  let grey = 0;
  for (let jj = -1; jj <= 1; jj += 1) {
    for (let ii = -1; ii <= 1; ii += 1) {
      const cx = cell[0] + ii;
      const cy = cell[1] + jj;
      const [dx, dy] = drift(cx, cy);
      const centre = [(cx + 0.5) * P + dx, (cy + 0.5) * P + dy];
      const lum = luma(centre[0] / d.w, centre[1] / d.h);
      const below = smooth(0, 9, centre[1] - frontY);
      const near = centre[1] <= frontY && d.front >= 0.001 ? 1 - smooth(0, 6, frontY - centre[1]) : 0;
      const r = Math.sqrt(lum) * 0.48 * P * (1 - below) + 0.75 * P * below;
      const cov = Math.min(1, Math.max(0, (r - Math.hypot(lx - centre[0], ly - centre[1])) * s + 0.5));
      if (cov > best) {
        best = cov;
        const faint = Math.min(1, lum * 0.55 * (1 + 0.6 * near));
        grey = (faint + (lum - faint) * below) * 255;
      }
    }
  }
  let col = COMPARTMENT.map((c) => c + (grey - c) * best);
  const m = smooth(4, 16, ly - frontY);
  const image = 255 * imageBox();
  col = col.map((c) => c + (image - c) * m);
  if (d.front >= 0.001 && d.front <= 0.999) {
    const line = (Math.floor(frontY * s) + 0.5) / s;
    const a = 0.35 * Math.min(1, Math.max(0, 1 - Math.abs(ly - line) * s));
    col = col.map((c, k) => c + (INK[k] - c) * a);
  }
  return col;
}

function developCase({ s, front, motion, preview = true, W = 150, H = 110, pitch = 7 }) {
  const edge = 256;
  const pw = 200;
  const ph = 150;
  const luma = new Uint8Array(pw * ph);
  for (let y = 0; y < ph; y += 1) {
    for (let x = 0; x < pw; x += 1) luma[y * pw + x] = Math.round(127.5 + 127.5 * Math.sin(x * 0.07) * Math.cos(y * 0.05));
  }
  const levels = new PreviewLevels(luma, pw, ph, edge);
  const ox = 13;
  const oy = 9;
  const crop = [0.5 / edge, 0.5 / edge, (pw - 1) / edge, (ph - 1) / edge];
  const d = { ox, oy, W, H, s, x: ox / s, y: oy / s, w: W / s, h: H / s, pitch, front, time: 12.345, motion, preview: preview ? levels : null, level: 0, crop, veil: 0.92 };
  d.level = preview ? levels.levelFor(crop, d.w, d.h, s) : 0;
  d.rows = {};
  const out = new Uint32Array(W * H);
  const rows = new Halftone().draw(out, d);
  let max = 0;
  let over2 = 0;
  for (let j = 0; j < rows; j += 1) {
    for (let i = 0; i < W; i += 1) {
      const ref = developReference(d, i, j);
      const got = channels(out[j * W + i]);
      const diff = Math.max(...got.map((v, k) => Math.abs(v - ref[k])));
      max = Math.max(max, diff);
      if (diff > 2) over2 += 1;
    }
  }
  return { rows, max, over2, pixels: rows * W, d };
}

test('the Canvas 2D halftone matches tiles.wgsl develop per pixel', () => {
  for (const c of [
    { s: 1, front: 0.3, motion: 1 },
    { s: 2, front: 0.3, motion: 1, pitch: 6 },
    { s: 1, front: 0.0005, motion: 0 },
    { s: 1.5, front: 0.7, motion: 1 },
    { s: 1, front: 0.5, motion: 1, preview: false },
  ]) {
    const r = developCase(c);
    assert.ok(r.rows > 0, 'some halftone rows');
    // Rounding coverage and colours before blending can shift a channel by a few levels.
    // Allow at most four levels of difference, with almost all pixels within two.
    // This catches changes that affect only a small area of the image.
    assert.ok(r.max <= 4, `${JSON.stringify(c)}: max difference ${r.max}`);
    assert.ok(r.over2 / r.pixels < 0.0001, `${JSON.stringify(c)}: ${r.over2} of ${r.pixels} pixels differ by more than 2`);
  }
});

test('the halftone stops 16 px below the front, where the continuous image takes over', () => {
  const r = developCase({ s: 1, front: 0.5, motion: 1 });
  const frontY = r.d.h * 0.5;
  assert.equal(r.rows, Math.ceil(frontY + 16 + r.d.y - r.d.oy - 0.5));
  assert.equal(developCase({ s: 1, front: 1, motion: 1 }).rows, 16, 'at front 1 only the top 16 px still resolve, as in the shader');
});

// ---- mosaic ------------------------------------------------------------------------------------

const CANVAS = CLEAR_RGB.map((c) => Math.round(c * 255));

function mosaicScene({ count, w = 300, h = 120, order = COL_MAJOR, opacity = 1, lift = false, cells }) {
  const grid = mosaicGrid(w, h, count, 1, order);
  const recs = new BandRecords();
  recs.push({ x: grid.ox, y: grid.oy, grid, start: 0, end: order === COL_MAJOR ? w : h, first: 0, count, tint: [0.16, 0.17, 0.19], opacity, lift });
  const ord = new Uint32Array(count).map((_, i) => count - 1 - i); // reversed: order ≠ identity
  return { grid, ord, m: { squares: recs.squares, bands: recs.buffer, bandCount: recs.count }, w, h, cells };
}

function cellsFor(count, f) {
  return new Uint32Array(count).map((_, i) => packCell({ group: 0, ...f(i), hash: (i * 97) & 255 }));
}

test('the mosaic repaints only squares whose cells changed, and only the blocks it touched', () => {
  const count = 5000;
  const cells = cellsFor(count, (i) => ({ state: i % 3 === 0 ? DONE : QUEUED, value: 40 }));
  const sc = mosaicScene({ count, cells, w: 400, h: 200 });
  const layer = new MosaicLayer();
  assert.equal(layer.sync(sc.m, sc.w, sc.h, 1, 1, count, sc.ord, 1, 1), 'layout');
  layer.paintAll(cells, sc.ord, 0);
  layer.takeDamage(() => {});
  const before = layer.pixels.slice();
  assert.equal(layer.sync(sc.m, sc.w, sc.h, 1, 1, count, sc.ord, 1, 1), '', 'nothing changed');

  // File 1234 sits at order position count − 1 − 1234.
  cells[1234] = packCell({ group: 0, state: FINAL, value: ERROR_VALUE, hash: 7 });
  layer.update(cells, sc.ord, [1234, 1235], 0);
  const rects = [];
  layer.takeDamage((x, y, w, h) => rects.push([x, y, w, h]));
  const q = Math.floor((count - 1 - 1234) / sc.grid.k);
  const r = layer.rect(q);
  let changed = 0;
  for (let i = 0; i < before.length; i += 1) {
    if (before[i] === layer.pixels[i]) continue;
    changed += 1;
    const x = i % sc.w;
    const y = Math.floor(i / sc.w);
    assert.ok(x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h, `pixel (${x}, ${y}) outside square ${q}`);
  }
  assert.ok(changed > 0, 'the square changed');
  assert.equal(rects.length, 1, 'one damaged block run');
  const [dx, dy, dw, dh] = rects[0];
  assert.ok(dx <= r.x && dy <= r.y && dx + dw >= r.x + r.w && dy + dh >= r.y + r.h);
});

test('120 graphite and white cells have inner seams and touching outer edges', () => {
  const count = 120;
  for (const order of [COL_MAJOR, ROW_MAJOR]) {
    const cells = cellsFor(count, i => ({ state: i % 2 === 0 ? ACTIVE : QUEUED, decay: 23 }));
    const sc = mosaicScene({ count, cells, order, w: 460, h: 168 });
    const layer = new MosaicLayer();
    layer.sync(sc.m, sc.w, sc.h, 1, 1, count, sc.ord, 1, 0);
    layer.paintAll(cells, sc.ord, 0.5);
    const before = layer.pixels.slice();
    for (let q = 0; q < count; q += 1) {
      const { x, y, w, h } = layer.rect(q);
      const active = sc.ord[q] % 2 === 0;
      const surface = active ? pack(250, 250, 250) : pack(17, 17, 18);
      const seam = active ? pack(...CANVAS) : pack(38, 38, 40);
      for (let j = y; j < y + h; j += 1) {
        for (let i = x; i < x + w; i += 1) {
          const edge = (i === x + w - 1 && x + w < sc.w) || (j === y + h - 1 && y + h < sc.h);
          assert.equal(before[j * sc.w + i], edge ? seam : surface);
        }
      }
    }
    layer.update(cells, sc.ord, [], 3);
    assert.deepEqual(layer.pixels, before, 'reduced motion disables shimmer and decay');
  }
});

test('only active files animate while the rest stay settled', () => {
  const count = 120;
  const cells = cellsFor(count, i => ({ state: i === 0 ? ACTIVE : i < 80 ? DONE : QUEUED, value: 46 }));
  const sc = mosaicScene({ count, cells, w: 920, h: 336 });
  const layer = new MosaicLayer();
  layer.sync(sc.m, sc.w, sc.h, 1, 1, count, sc.ord, 1, 1);
  layer.paintAll(cells, sc.ord, 0);
  const before = layer.pixels.slice();
  const rect = layer.rect(count - 1); // reverse order
  assert.equal(rect.x + rect.w, sc.w);
  assert.equal(rect.y + rect.h, sc.h);
  layer.update(cells, sc.ord, [], 0.3);
  let changed = 0;
  for (let i = 0; i < before.length; i += 1) {
    if (before[i] === layer.pixels[i]) continue;
    changed += 1;
    assert.ok(i % sc.w >= rect.x && Math.floor(i / sc.w) >= rect.y);
  }
  assert.ok(changed > 0.7 * rect.w * rect.h);
});

test('a colour-only change recolours the mosaic exactly as a fresh paint would', () => {
  const count = 3000;
  const cells = cellsFor(count, (i) => ({ state: [QUEUED, ACTIVE, DONE, FINAL][i % 4], value: i % 4 === 3 ? (i % 8 === 3 ? ERROR_VALUE : 0) : 60 }));
  for (const order of [COL_MAJOR, ROW_MAJOR]) {
    const lit = mosaicScene({ count, cells, order, opacity: 0.35, lift: true, w: 240, h: 160 });
    const plain = mosaicScene({ count, cells, order, w: 240, h: 160 });
    const a = new MosaicLayer();
    a.sync(plain.m, 240, 160, 1, 1, count, plain.ord, 1, 1);
    a.paintAll(cells, plain.ord, 2.5);
    assert.equal(a.sync(lit.m, 240, 160, 1, 1, count, lit.ord, 1, 1), 'look');
    a.paintAll(null, lit.ord, 2.5);
    const b = new MosaicLayer();
    b.sync(lit.m, 240, 160, 1, 1, count, lit.ord, 1, 1);
    b.paintAll(cells, lit.ord, 2.5);
    assert.deepEqual(a.pixels, b.pixels);
    // Dimmed to 0.35 over the canvas colour: no pixel is brighter than 0.35 white + 0.65 canvas.
    for (const p of b.pixels) assert.ok((p & 255) <= Math.ceil(0.35 * 255 + 0.65 * CANVAS[0]));
  }
});

test('a decaying square repaints only when its 8-bit colour changes', () => {
  const count = 64;
  const cells = cellsFor(count, () => ({ state: DONE, value: 50 }));
  const sc = mosaicScene({ count, cells, w: 64, h: 64 });
  const layer = new MosaicLayer();
  layer.sync(sc.m, 64, 64, 1, 1, count, sc.ord, 1, 1);
  layer.paintAll(cells, sc.ord, 0);
  layer.takeDamage(() => {});
  // Same cell, same colour: no damage.
  layer.update(cells, sc.ord, [0, count], 0);
  let runs = 0;
  layer.takeDamage(() => (runs += 1));
  assert.equal(runs, 0);
  cells[5] = packCell({ group: 0, state: DONE, value: 50, hash: (5 * 97) & 255, decay: 20 });
  layer.update(cells, sc.ord, [5, 6], 0);
  layer.takeDamage(() => (runs += 1));
  assert.equal(runs, 1);
});

// ---- adapter choice ----------------------------------------------------------------------------

test('a software WebGPU adapter is never used to draw', () => {
  assert.equal(isSoftwareAdapter({ info: { isFallbackAdapter: true } }), true);
  assert.equal(isSoftwareAdapter({ isFallbackAdapter: true, info: {} }), true);
  assert.equal(isSoftwareAdapter({ info: { vendor: 'google', architecture: 'swiftshader' } }), true);
  assert.equal(isSoftwareAdapter({ info: { description: 'Microsoft Basic Render Driver' } }), true);
  assert.equal(isSoftwareAdapter({ info: { vendor: 'mesa', device: 'llvmpipe (LLVM 15.0.7, 256 bits)' } }), true);
  assert.equal(isSoftwareAdapter({ info: { vendor: 'nvidia', architecture: 'ampere', isFallbackAdapter: false } }), false);
  assert.equal(isSoftwareAdapter({ info: { vendor: 'intel', architecture: 'gen-12lp' } }), false);
});
