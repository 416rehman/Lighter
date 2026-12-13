import test from 'node:test';
import assert from 'node:assert/strict';

import { coverKept, loupeFit, imageRect, divider, dividerSegments, loupeLabelForm, formatScore, COVER, CONTAIN, INLINE, TWO_LINES, THREE_LINES } from '../js/loupe.js';

const SLAB = { x: 0, y: 0, w: 920, h: 336 };
const at = (x, y) => ({ x, y });
const size = (w, h) => ({ w, h });
const near = (actual, expected) => assert.ok(actual.every((v, i) => Math.abs(v - expected[i]) < 1e-6), `${actual} ≉ ${expected}`);

test('fit switches to contain past twice the aspect', () => {
  assert.equal(loupeFit(size(3000, 2000), size(920, 336)), COVER);
  assert.ok(Math.abs(coverKept(size(3000, 2000), size(920, 336)) - 0.5478) < 1e-3);
  assert.equal(loupeFit(size(2000, 3000), size(920, 336)), CONTAIN, 'portrait image, landscape slab');
  assert.equal(loupeFit(size(6000, 1000), size(360, 640)), CONTAIN, 'panorama in a portrait window');
  assert.equal(loupeFit(size(1000, 1000), size(600, 600)), COVER);
});

test('image rects cover or contain, and zoom about the anchor', () => {
  const r = imageRect(size(3000, 2000), SLAB, COVER, 1, at(460, 168));
  assert.ok(Math.abs(r.w - 920) < 1e-9 && Math.abs(r.x) < 1e-9);
  assert.ok(Math.abs(r.h - 613.333) < 0.01 && r.y < 0);
  const c = imageRect(size(2000, 3000), SLAB, CONTAIN, 1, at(460, 168));
  near([c.h, c.y, c.w, c.x], [336, 0, 224, 348]);
  let z = imageRect(size(3000, 2000), SLAB, COVER, 2, at(100, 100));
  near([z.w, z.x], [1840, -100]);
  z = imageRect(size(3000, 2000), SLAB, COVER, 2, at(460, 168));
  near([z.x], [-460]);
  z = imageRect(size(3000, 2000), SLAB, COVER, 20, at(0, 0));
  near([z.w], [920 * 8]);
});

test('the divider stays on the image and spans only its visible height', () => {
  const c = imageRect(size(2000, 3000), SLAB, CONTAIN, 1, at(460, 168));
  const d0 = divider(c, SLAB, 10);
  near([d0.x, d0.top, d0.bottom, d0.nodeY], [348, 0, 336, 168]);
  const portrait = { x: 0, y: 0, w: 360, h: 640 };
  const wide = imageRect(size(6000, 1000), portrait, CONTAIN, 1, at(180, 320));
  const d = divider(wide, portrait, 500);
  near([d.x, d.top, d.bottom], [360, 290, 350]);
  near(dividerSegments(d, true, []).flat(), [290, 314, 326, 350]);
});

test('the divider breaks around the labels it crosses', () => {
  const d = { x: 400, top: 0, bottom: 336, nodeY: 168 };
  const boxes = [{ x: 380, y: 300, w: 100, h: 19 }, { x: 500, y: 280, w: 50, h: 19 }];
  assert.deepEqual(dividerSegments(d, true, boxes), [[0, 162], [174, 297], [322, 336]]);
});

test('label forms follow the width with hysteresis', () => {
  const m = { left: 160, right: 280, leftLine: 80, rightLine: 190 };
  assert.equal(loupeLabelForm(920, m), INLINE);
  assert.equal(loupeLabelForm(525, m), INLINE);
  assert.equal(loupeLabelForm(524, m), TWO_LINES);
  assert.equal(loupeLabelForm(340, m), TWO_LINES);
  assert.equal(loupeLabelForm(339, m), THREE_LINES);
  assert.equal(loupeLabelForm(530, m, TWO_LINES), TWO_LINES);
  assert.equal(loupeLabelForm(533, m, TWO_LINES), INLINE);
});

test('scores read as whole points, dots while unknown', () => {
  assert.equal(formatScore(94.3), 'SSIM 94');
  assert.equal(formatScore(100), 'SSIM 100');
  assert.equal(formatScore(null), 'SSIM ···');
  assert.equal(formatScore(NaN), 'SSIM ···');
  assert.equal(formatScore(-3), 'SSIM 0');
});
