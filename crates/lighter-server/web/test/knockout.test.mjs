import { test } from 'node:test';
import assert from 'node:assert/strict';

import { KNOCK_SCALE, fillCounters, distanceToInk, buildKnockout, knockoutDistance } from '../js/knockout.js';

function brute(mask, w, h) {
  const out = new Float64Array(w * h);
  for (let y = 0; y < h; y += 1) {
    for (let x = 0; x < w; x += 1) {
      let best = Infinity;
      for (let j = 0; j < h; j += 1) for (let i = 0; i < w; i += 1) if (mask[j * w + i]) best = Math.min(best, Math.hypot(i - x, j - y));
      out[y * w + x] = best;
    }
  }
  return out;
}

test('the distance transform is exact Euclidean distance to the nearest ink texel', () => {
  let seed = 7;
  const rand = () => ((seed = (seed * 1103515245 + 12345) >>> 0) / 2 ** 32);
  for (const [w, h] of [[17, 11], [32, 9], [5, 23]]) {
    const mask = new Uint8Array(w * h);
    for (let i = 0; i < mask.length; i += 1) mask[i] = rand() < 0.06 ? 1 : 0;
    mask[0] = 1;
    const got = distanceToInk(mask, w, h);
    const want = brute(mask, w, h);
    for (let i = 0; i < mask.length; i += 1) assert.ok(Math.abs(got[i] - want[i]) < 1e-6, `${w}×${h} at ${i}: ${got[i]} vs ${want[i]}`);
  }
});

test('counters are ink: a closed ring fills, an open hook does not', () => {
  const w = 9;
  const h = 9;
  const ring = new Uint8Array(w * h);
  for (let y = 2; y <= 6; y += 1) for (let x = 2; x <= 6; x += 1) ring[y * w + x] = y === 2 || y === 6 || x === 2 || x === 6 ? 1 : 0;
  const filled = fillCounters(ring, w, h);
  assert.equal(filled[4 * w + 4], 1, 'the counter is filled');
  assert.equal(filled[0], 0, 'outside stays empty');
  const hook = ring.slice();
  hook[6 * w + 4] = 0; // open the bottom
  assert.equal(fillCounters(hook, w, h)[4 * w + 4], 0);
});

/** A 2D context stand-in that rasterises axis-aligned fillRect under a scale + translate transform. */
function fakeCanvas(w, h) {
  const alpha = new Uint8ClampedArray(w * h * 4);
  let m = [1, 0, 0, 1, 0, 0];
  const ctx = {
    font: '',
    fillStyle: '',
    textAlign: '',
    textBaseline: '',
    setTransform: (a, b, c, d, e, f) => (m = [a, b, c, d, e, f]),
    measureText: () => ({ actualBoundingBoxLeft: 0, actualBoundingBoxRight: 0, actualBoundingBoxAscent: 0, actualBoundingBoxDescent: 0 }),
    fillText: () => {},
    fillRect: (x, y, rw, rh) => {
      const x0 = Math.round(m[0] * x + m[4]);
      const y0 = Math.round(m[3] * y + m[5]);
      const x1 = Math.round(m[0] * (x + rw) + m[4]);
      const y1 = Math.round(m[3] * (y + rh) + m[5]);
      for (let j = Math.max(0, y0); j < Math.min(h, y1); j += 1) for (let i = Math.max(0, x0); i < Math.min(w, x1); i += 1) alpha[(j * w + i) * 4 + 3] = 255;
    },
    getImageData: () => ({ data: alpha }),
  };
  return { width: w, height: h, getContext: () => ctx };
}

test('a knockout box reads 0 inside, the distance outside, and Infinity beyond its padding', () => {
  const range = 8;
  const k = buildKnockout([], [{ x: -50, y: -10, w: 100, h: 20 }], range, fakeCanvas);
  assert.ok(k);
  assert.equal(k.width, (k.box[2] - k.box[0]) * KNOCK_SCALE);
  assert.ok(k.box[0] <= -50 - range && k.box[2] >= 50 + range, 'padded by the range');
  assert.equal(knockoutDistance(k, 0, 0), 0);
  for (const d of [1, 2.5, 4, 6]) {
    const got = knockoutDistance(k, 50 + d, 0);
    assert.ok(Math.abs(got - d) <= 0.5, `${d} px right of the box: ${got}`);
  }
  assert.ok(knockoutDistance(k, 0, 10 + 5) > 4.4 && knockoutDistance(k, 0, 10 + 5) < 5.6);
  assert.ok(knockoutDistance(k, 50 + range - 0.5, 0) >= range - 1, 'saturates at the range');
  assert.equal(knockoutDistance(k, 200, 0), Infinity);
  assert.equal(knockoutDistance(null, 0, 0), Infinity);
  assert.equal(buildKnockout([{ text: '', font: '', x: 0, baseline: 0 }], [], range, fakeCanvas), null, 'no ink, no knockout');
});
