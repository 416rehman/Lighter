import test from 'node:test';
import assert from 'node:assert/strict';

import { bearerProtocol, dispositionName } from '../js/api.js';
import { coverCrop, veilFor, previewEdgeFor, longestTileEdge, fitLuma } from '../js/preview.js';

test('bearer subprotocol is base64url of the UTF-8 token, unpadded', () => {
  assert.equal(bearerProtocol('test-token-123'), 'lighter.bearer.dGVzdC10b2tlbi0xMjM');
  const p = bearerProtocol('ü?>~');
  assert.match(p, /^lighter\.bearer\.[A-Za-z0-9_-]+$/, 'only token characters (RFC 7230)');
  assert.equal(Buffer.from(p.slice('lighter.bearer.'.length), 'base64url').toString('utf8'), 'ü?>~');
});

test('download names come from Content-Disposition, filename* first', () => {
  assert.equal(dispositionName('attachment; filename="hero.webp"'), 'hero.webp');
  assert.equal(dispositionName('attachment; filename=plain.png'), 'plain.png');
  assert.equal(dispositionName(`attachment; filename="fallback.png"; filename*=UTF-8''caf%C3%A9.png`), 'café.png');
  assert.equal(dispositionName('attachment; filename="a \\"quoted\\" name.pdf"'), 'a "quoted" name.pdf');
  assert.equal(dispositionName(''), '');
  assert.equal(dispositionName('inline'), '');
});

test('cover crop keeps the tile aspect and centres on the luma centroid', () => {
  const wide = { width: 200, height: 100, centroid: [0.9, 0.5] };
  const [u0, v0, us, vs] = coverCrop(wide, 0.5);
  assert.equal(v0, 0);
  assert.equal(vs, 1);
  assert.ok(Math.abs(us - 0.25) < 1e-9);
  assert.ok(Math.abs(u0 - 0.75) < 1e-9, 'clamped to the right edge');
  const tall = { width: 100, height: 400, centroid: [0.5, 0.5] };
  const c = coverCrop(tall, 1);
  assert.deepEqual([c[0], c[2]], [0, 1]);
  assert.ok(Math.abs(c[1] - 0.375) < 1e-9 && Math.abs(c[3] - 0.25) < 1e-9);
});

test('the veil keeps the label band at or below 0.45 luma, within 0.38–0.62', () => {
  const plate = (value) => ({ luma: new Uint8Array(64 * 64).fill(value), width: 64, height: 64 });
  const full = [0, 0, 1, 1];
  assert.equal(veilFor(plate(255), full, 0.2), 0.45);
  assert.equal(veilFor(plate(0), full, 0.2), 0.62);
  const mid = veilFor(plate(200), full, 0.2);
  assert.ok(Math.abs(mid - Math.min(0.62, 0.45 / (200 / 255))) < 1e-9);
  assert.ok(mid * (200 / 255) <= 0.45 + 1e-9);
});

test('preview edges follow the DESIGN.md §10.11 table for N and the monitor', () => {
  const counts = [1, 2, 3, 5, 10, 24, 50, 100];
  const table = [
    [[1366, 720], [2048, 1536, 1536, 1024, 768, 384, 384, 192]],
    [[1280, 752], [2048, 1536, 1536, 1024, 768, 384, 384, 192]],
    [[1920, 1032], [2048, 2048, 1536, 1024, 768, 512, 384, 256]],
    [[3840, 2160], [2048, 2048, 1536, 1024, 768, 512, 384, 256]],
    [[1170, 2532], [2048, 2048, 1536, 1024, 768, 512, 384, 256]], // a portrait phone
  ];
  for (const [screen, edges] of table) {
    assert.deepEqual(counts.map((n) => previewEdgeFor(n, screen)), edges, screen.join(' × '));
  }
  assert.equal(previewEdgeFor(101, [1920, 1080]), 0, 'no previews above 100 files');
  assert.equal(previewEdgeFor(0, [1920, 1080]), 0);
});

test('the row solver picks render 06 for 24 files at 920 × 336', () => {
  // 2 rows of 12 tiles, 76.7 × 168: the longest edge is the row height.
  assert.equal(longestTileEdge(24, 920, 336), 168);
  assert.equal(longestTileEdge(1, 920, 336), 920);
  assert.equal(longestTileEdge(2, 336, 920), 460, 'N = 2 stacks in portrait');
});

test('fitting a luma preview area-averages it to the edge and keeps the centroid', () => {
  // 4 × 2 with a bright right half; long edge 2 → 2 × 1.
  const p = { luma: Uint8Array.from([0, 0, 200, 200, 0, 0, 100, 100]), width: 4, height: 2, centroid: [0.75, 0.5] };
  const out = fitLuma(p, 2);
  assert.equal(out.width, 2);
  assert.equal(out.height, 1);
  assert.deepEqual([...out.luma], [0, 150]);
  assert.deepEqual(out.centroid, [0.75, 0.5]);
  assert.equal(fitLuma(p, 4), p, 'a preview that fits is returned as is');
  // Non-integer ratios still cover every source pixel once: the mean is preserved.
  const big = { luma: new Uint8Array(1000 * 3).map((_, i) => i % 251), width: 1000, height: 3 };
  const small = fitLuma(big, 256);
  assert.equal(small.width, 256);
  assert.equal(small.height, 1);
  const mean = (a) => a.reduce((x, y) => x + y, 0) / a.length;
  assert.ok(Math.abs(mean(small.luma) - mean(big.luma)) < 1);
});
