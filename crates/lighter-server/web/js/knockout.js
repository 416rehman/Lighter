// The IDLE title knockout: a distance field of the title and hint ink,
// counters filled, that the dot field samples at each dot centre and fades with
// smoothstep(4k, 6k, d). Built on an offscreen canvas once per (title size, text scale, strings)
// and cached; resizes only move it.

/** Distance-field texels per logical px. */
export const KNOCK_SCALE = 2;
const INK_ALPHA = 128;
const FAR = 1e20;

/**
 * Ink with its counters filled: every cell not reachable from the border through non-ink
 * (4-connected) becomes ink, so the dots inside an `e` or `R` bowl are knocked out with the
 * letter.
 */
export function fillCounters(mask, w, h) {
  const out = Uint8Array.from(mask);
  const seen = new Uint8Array(w * h);
  const stack = [];
  const push = (i) => {
    if (!seen[i] && !out[i]) {
      seen[i] = 1;
      stack.push(i);
    }
  };
  for (let x = 0; x < w; x += 1) {
    push(x);
    push((h - 1) * w + x);
  }
  for (let y = 0; y < h; y += 1) {
    push(y * w);
    push(y * w + w - 1);
  }
  while (stack.length > 0) {
    const i = stack.pop();
    const x = i % w;
    if (x > 0) push(i - 1);
    if (x < w - 1) push(i + 1);
    if (i >= w) push(i - w);
    if (i < (h - 1) * w) push(i + w);
  }
  for (let i = 0; i < out.length; i += 1) if (!seen[i]) out[i] = 1;
  return out;
}

/** 1-D squared distance transform (Felzenszwalb & Huttenlocher) of `f` into `d`. */
function edt1d(f, n, d, v, z) {
  const meet = (q, p) => (f[q] + q * q - (f[p] + p * p)) / (2 * q - 2 * p);
  let k = 0;
  v[0] = 0;
  z[0] = -Infinity;
  z[1] = Infinity;
  for (let q = 1; q < n; q += 1) {
    let s = meet(q, v[k]);
    while (s <= z[k]) {
      k -= 1;
      s = meet(q, v[k]);
    }
    k += 1;
    v[k] = q;
    z[k] = s;
    z[k + 1] = Infinity;
  }
  k = 0;
  for (let q = 0; q < n; q += 1) {
    while (z[k + 1] < q) k += 1;
    const p = v[k];
    d[q] = (q - p) * (q - p) + f[p];
  }
}

/** Euclidean distance (texels) from every cell to the nearest ink cell; 0 on ink. */
export function distanceToInk(mask, w, h) {
  const grid = new Float64Array(w * h);
  for (let i = 0; i < grid.length; i += 1) grid[i] = mask[i] ? 0 : FAR;
  const n = Math.max(w, h);
  const f = new Float64Array(n);
  const d = new Float64Array(n);
  const v = new Int32Array(n);
  const z = new Float64Array(n + 1);
  for (let x = 0; x < w; x += 1) {
    for (let y = 0; y < h; y += 1) f[y] = grid[y * w + x];
    edt1d(f, h, d, v, z);
    for (let y = 0; y < h; y += 1) grid[y * w + x] = d[y];
  }
  for (let y = 0; y < h; y += 1) {
    const row = y * w;
    for (let x = 0; x < w; x += 1) f[x] = grid[row + x];
    edt1d(f, w, d, v, z);
    for (let x = 0; x < w; x += 1) grid[row + x] = d[x];
  }
  const out = new Float32Array(w * h);
  for (let i = 0; i < out.length; i += 1) out[i] = Math.sqrt(grid[i]);
  return out;
}

/**
 * The knockout of `items` (`{ text, font, x, baseline }`, centred on `x`) and `boxes`
 * (`{ x, y, w, h }`, drawn as solid ink), slab-local logical px. `range` (logical px) is what 1.0
 * in the texture stands for; it pads the box, so anything outside it is at least `range` away.
 * Returns `{ box: [x0, y0, x1, y1], width, height, data: Uint8Array (r8), range }`, or null when
 * there is no ink.
 */
export function buildKnockout(items, boxes, range, makeCanvas = defaultCanvas) {
  const probe = makeCanvas(1, 1).getContext('2d');
  let x0 = Infinity;
  let y0 = Infinity;
  let x1 = -Infinity;
  let y1 = -Infinity;
  const placed = [];
  for (const it of items) {
    if (!it.text) continue;
    probe.font = it.font;
    probe.textAlign = 'center';
    probe.textBaseline = 'alphabetic';
    const m = probe.measureText(it.text);
    placed.push(it);
    x0 = Math.min(x0, it.x - m.actualBoundingBoxLeft);
    x1 = Math.max(x1, it.x + m.actualBoundingBoxRight);
    y0 = Math.min(y0, it.baseline - m.actualBoundingBoxAscent);
    y1 = Math.max(y1, it.baseline + m.actualBoundingBoxDescent);
  }
  for (const b of boxes) {
    x0 = Math.min(x0, b.x);
    y0 = Math.min(y0, b.y);
    x1 = Math.max(x1, b.x + b.w);
    y1 = Math.max(y1, b.y + b.h);
  }
  if (!(x1 > x0 && y1 > y0)) return null;
  const pad = Math.ceil(range) + 1;
  const bx0 = Math.floor(x0) - pad;
  const by0 = Math.floor(y0) - pad;
  const bx1 = Math.ceil(x1) + pad;
  const by1 = Math.ceil(y1) + pad;
  const width = (bx1 - bx0) * KNOCK_SCALE;
  const height = (by1 - by0) * KNOCK_SCALE;
  const canvas = makeCanvas(width, height);
  const ctx = canvas.getContext('2d', { willReadFrequently: true });
  ctx.setTransform(KNOCK_SCALE, 0, 0, KNOCK_SCALE, -bx0 * KNOCK_SCALE, -by0 * KNOCK_SCALE);
  ctx.fillStyle = '#fff';
  ctx.textAlign = 'center';
  ctx.textBaseline = 'alphabetic';
  for (const it of placed) {
    ctx.font = it.font;
    ctx.fillText(it.text, it.x, it.baseline);
  }
  for (const b of boxes) ctx.fillRect(b.x, b.y, b.w, b.h);
  const rgba = ctx.getImageData(0, 0, width, height).data;
  const mask = new Uint8Array(width * height);
  for (let i = 0; i < mask.length; i += 1) mask[i] = rgba[i * 4 + 3] >= INK_ALPHA ? 1 : 0;
  const dist = distanceToInk(fillCounters(mask, width, height), width, height);
  const data = new Uint8Array(width * height);
  const scale = 255 / (range * KNOCK_SCALE);
  for (let i = 0; i < data.length; i += 1) data[i] = Math.min(255, Math.round(dist[i] * scale));
  return { box: [bx0, by0, bx1, by1], width, height, data, range };
}

function defaultCanvas(w, h) {
  if (typeof OffscreenCanvas === 'function') return new OffscreenCanvas(w, h);
  const c = document.createElement('canvas');
  c.width = w;
  c.height = h;
  return c;
}

/** Distance (logical px) at slab-local logical (x, y) from a knockout, bilinear; Infinity outside. */
export function knockoutDistance(k, x, y) {
  if (!k) return Infinity;
  const [x0, y0, x1, y1] = k.box;
  if (x < x0 || y < y0 || x > x1 || y > y1) return Infinity;
  const fx = Math.min(k.width - 1, Math.max(0, (x - x0) * KNOCK_SCALE - 0.5));
  const fy = Math.min(k.height - 1, Math.max(0, (y - y0) * KNOCK_SCALE - 0.5));
  const ix = Math.floor(fx);
  const iy = Math.floor(fy);
  const ax = fx - ix;
  const ay = fy - iy;
  const jx = Math.min(k.width - 1, ix + 1);
  const jy = Math.min(k.height - 1, iy + 1);
  const at = (px, py) => k.data[py * k.width + px];
  const v = (at(ix, iy) * (1 - ax) + at(jx, iy) * ax) * (1 - ay) + (at(ix, jy) * (1 - ax) + at(jx, jy) * ax) * ay;
  return (v / 255) * k.range;
}
