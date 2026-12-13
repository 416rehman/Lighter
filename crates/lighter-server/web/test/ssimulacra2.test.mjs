import test from 'node:test';
import assert from 'node:assert/strict';

import { ssimulacra2 } from '../js/ssimulacra2.js';

/** A deterministic photo-like RGBA test image: gradients plus texture. */
function image(w, h, alpha = 255) {
  const px = new Uint8ClampedArray(w * h * 4);
  for (let y = 0; y < h; y += 1) {
    for (let x = 0; x < w; x += 1) {
      const i = (y * w + x) * 4;
      px[i] = (x * 255) / w;
      px[i + 1] = (y * 255) / h;
      px[i + 2] = 128 + 60 * Math.sin(x / 3) * Math.cos(y / 5);
      px[i + 3] = alpha;
    }
  }
  return px;
}

/** Deterministic noise of ±amp on every channel. */
function noisy(px, amp) {
  const out = new Uint8ClampedArray(px);
  let seed = 7;
  for (let i = 0; i < out.length; i += 1) {
    if (i % 4 === 3) continue;
    seed = (seed * 1103515245 + 12345) >>> 0;
    out[i] = px[i] + ((seed >>> 16) % (2 * amp + 1)) - amp;
  }
  return out;
}

test('identical images score 100, different sizes 0', () => {
  const a = image(64, 48);
  assert.equal(ssimulacra2(a, new Uint8ClampedArray(a), 64, 48), 100);
  assert.equal(ssimulacra2(a, image(48, 64), 32, 32), 0);
});

test('more distortion scores lower, within 0–100', () => {
  const a = image(96, 80);
  const light = ssimulacra2(a, noisy(a, 2), 96, 80);
  const heavy = ssimulacra2(a, noisy(a, 24), 96, 80);
  assert.ok(light < 100 && light > 70, `light noise ${light}`);
  assert.ok(heavy < light, `heavy ${heavy} < light ${light}`);
  assert.ok(heavy > -100);
});

test('tiny images are padded and alpha is judged on dark and light backgrounds', () => {
  const tiny = image(5, 3);
  const score = ssimulacra2(tiny, noisy(tiny, 10), 5, 3);
  assert.ok(Number.isFinite(score) && score < 100);
  const a = image(40, 40, 128);
  const b = noisy(a, 6);
  const s = ssimulacra2(a, b, 40, 40);
  assert.ok(Number.isFinite(s) && s < 100);
});
