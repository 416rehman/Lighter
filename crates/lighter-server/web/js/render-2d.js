// Canvas rendering for browsers without a hardware WebGPU adapter.
// Use the same scene data, formulas and colours as the shaders. The
// halftone of a developing image, the graded previews and the mosaic are written as pixels, only
// what changed since the last frame is redrawn, and nothing caps the frame rate: the stage asks
// for frames while something visible moves and for none at rest.

import { CLEAR_RGB, TILE_FLOATS, BAND_WORDS, NONE, KIND_VISUAL, T_QUEUED, T_ACTIVE, T_ERROR, showActivity } from './scene.js';
import { knockoutDistance } from './knockout.js';
import { ROW_MAJOR, squareRect, waveformLayout } from './layout.js';

const SLOTS = 128;
const LEVELS = 3; // preview levels e, ½ and ¼, as the WebGPU atlas keeps them (one below 128 px)
const BLOCK = 64; // mosaic damage is collected on 64 × 64 device-pixel blocks
const NO_SQUARE = 0xffffffff;
const FOLD_QUEUED = 0;
const FOLD_ACTIVE = 1;
const FOLD_ERROR = 2;
const FOLD_DONE = 3;

const rgb = (hex) => [parseInt(hex.slice(1, 3), 16), parseInt(hex.slice(3, 5), 16), parseInt(hex.slice(5, 7), 16)];
const CANVAS = CLEAR_RGB.map((c) => Math.round(c * 255));
const COMPARTMENT = rgb('#111112');
const FRONTIER = 250; // #FAFAFA
const HAIR1 = rgb('#262628');
const HAIR2 = rgb('#323235');
const INK = rgb('#F4F4F5');
const css = {
  canvas: '#141415',
  compartment: '#111112',
  hair1: '#262628',
  hair2: '#323235',
  hair3: '#3E3E42',
  muted: '#71717A',
  ink: '#F4F4F5',
  matte: '#1C1C1E',
  noPreview: 'rgb(77,77,77)', // tiles.wgsl image_box without a preview: 0.3
};

const LITTLE = new Uint8Array(new Uint32Array([1]).buffer)[0] === 1;
/** An opaque pixel as the Uint32 view of `ImageData` stores it. */
export const pack = LITTLE ? (r, g, b, a = 255) => ((a << 24) | (b << 16) | (g << 8) | r) >>> 0 : (r, g, b, a = 255) => ((r << 24) | (g << 16) | (b << 8) | a) >>> 0;
const red = LITTLE ? (p) => p & 255 : (p) => p >>> 24;
const green = LITTLE ? (p) => (p >>> 8) & 255 : (p) => (p >>> 16) & 255;
const blue = LITTLE ? (p) => (p >>> 16) & 255 : (p) => (p >>> 8) & 255;
const CANVAS_PX = pack(...CANVAS);
const COMPARTMENT_PX = pack(...COMPARTMENT);
/** A preview's continuous image when no preview arrived yet (tiles.wgsl `image_box`: 0.3). */
const NO_PREVIEW = 0.3;

function hash1(x) {
  const s = Math.sin(x * 91.3458) * 47453.5453;
  return s - Math.floor(s);
}

const smooth = (a, b, x) => {
  const t = Math.min(1, Math.max(0, (x - a) / (b - a)));
  return t * t * (3 - 2 * t);
};

/**
 * Match the shader hash for integer coordinates in field.wgsl and tiles.wgsl.
 * Both renderers must produce the same pattern at every lattice point.
 */
export function hash21(x, y) {
  let h = (Math.imul(x, 0x8da6b343) ^ Math.imul(y, 0xd8163841)) >>> 0;
  h = Math.imul(h ^ (h >>> 16), 0x7feb352d) >>> 0;
  h = Math.imul(h ^ (h >>> 15), 0x846ca68b) >>> 0;
  return ((h ^ (h >>> 16)) >>> 8) / 16777216;
}

/** Value noise on the integer lattice (field.wgsl and tiles.wgsl `vnoise`). */
export function vnoise(x, y) {
  const ix = Math.floor(x);
  const iy = Math.floor(y);
  const fx = x - ix;
  const fy = y - iy;
  const ux = fx * fx * (3 - 2 * fx);
  const uy = fy * fy * (3 - 2 * fy);
  const a = hash21(ix, iy);
  const b = hash21(ix + 1, iy);
  const c = hash21(ix, iy + 1);
  const d = hash21(ix + 1, iy + 1);
  const top = a + (b - a) * ux;
  return top + (c + (d - c) * ux - top) * uy;
}

/** tiles.wgsl `graded`: the veil multiplier, then a quarter of the smoothstep S-curve. */
export function graded(raw, veil) {
  const v = raw * veil;
  return v + (v * v * (3 - 2 * v) - v) * 0.25;
}

/**
 * One atlas level from the one above: 2 × 2 box with rounding, exactly as render-gpu.js `halve`
 * builds the WebGPU atlas (kept here so a Canvas 2D page never fetches the WebGPU module).
 */
export function halve({ luma, width, height }) {
  const w = Math.max(1, Math.ceil(width / 2));
  const h = Math.max(1, Math.ceil(height / 2));
  const out = new Uint8Array(w * h);
  for (let y = 0; y < h; y += 1) {
    const y0 = Math.min(height - 1, 2 * y);
    const y1 = Math.min(height - 1, 2 * y + 1);
    for (let x = 0; x < w; x += 1) {
      const x0 = Math.min(width - 1, 2 * x);
      const x1 = Math.min(width - 1, 2 * x + 1);
      out[y * w + x] = (luma[y0 * width + x0] + luma[y0 * width + x1] + luma[y1 * width + x0] + luma[y1 * width + x1] + 2) >> 2;
    }
  }
  return { luma: out, width: w, height: h };
}

/** A preview's luma and its ½ and ¼ levels, sampled like the WebGPU atlas (bilinear per level). */
export class PreviewLevels {
  constructor(luma, width, height, edge) {
    this.edge = edge;
    this.levels = [{ luma, width, height }];
    const count = edge >= 128 ? LEVELS : 1;
    while (this.levels.length < count) this.levels.push(halve(this.levels.at(-1)));
  }

  /** tiles.wgsl `preview_level`: the level with at most 2 texels per device pixel. */
  levelFor(crop, w, h, dpr) {
    const ratio = Math.max((crop[2] * this.edge) / Math.max(w * dpr, 1), (crop[3] * this.edge) / Math.max(h * dpr, 1));
    const level = Math.ceil(Math.log2(Math.max(ratio, 1e-4) / 2));
    return Math.min(this.levels.length - 1, Math.max(0, level));
  }
}

/**
 * tiles.wgsl `image_box` (four bilinear taps a quarter device pixel around each pixel centre, at
 * the dots' level, graded; 0.3 without a preview), 0..255, for rows [j0, j1) of tile `d`.
 */
export function imageBox(values, d, j0, j1) {
  const { ox, oy, W, s } = d;
  if (!d.preview) {
    values.fill(NO_PREVIEW * 255, j0 * W, j1 * W);
    return;
  }
  const { luma, width: lw, height: lh } = d.preview.levels[d.level];
  const size = Math.max(1, d.preview.edge >> d.level);
  const [u0, v0, us, vs] = d.crop;
  const du = (us / Math.max(d.w * s, 1)) * 0.25;
  const dv = (vs / Math.max(d.h * s, 1)) * 0.25;
  const tap = (u, v) => {
    const x = Math.min(lw - 1, Math.max(0, u * size - 0.5));
    const y = Math.min(lh - 1, Math.max(0, v * size - 0.5));
    const xa = Math.floor(x);
    const ya = Math.floor(y);
    const xb = xa + 1 < lw ? xa + 1 : xa;
    const rowA = ya * lw;
    const rowB = (ya + 1 < lh ? ya + 1 : ya) * lw;
    const top = luma[rowA + xa] + (luma[rowA + xb] - luma[rowA + xa]) * (x - xa);
    return top + (luma[rowB + xa] + (luma[rowB + xb] - luma[rowB + xa]) * (x - xa) - top) * (y - ya);
  };
  for (let j = j0; j < j1; j += 1) {
    const v = v0 + Math.min(1, Math.max(0, ((oy + j + 0.5) / s - d.y) / d.h)) * vs;
    for (let i = 0; i < W; i += 1) {
      const u = u0 + Math.min(1, Math.max(0, ((ox + i + 0.5) / s - d.x) / d.w)) * us;
      const raw = (tap(u - du, v - dv) + tap(u + du, v - dv) + tap(u - du, v + dv) + tap(u + du, v + dv)) / (4 * 255);
      values[j * W + i] = 255 * graded(raw, d.veil);
    }
  }
}

/**
 * The develop effect of tiles.wgsl (`develop` and `drift`) as pixels. Each lattice cell is
 * evaluated once (drift, luma, radius, grey) and splatted into the pixels whose own cell is within
 * one cell of it, keeping the highest coverage, which is the shader's max over its 3 × 3
 * neighbours. Rows at least 16 px below the front are the continuous image, copied by the caller.
 */
export class Halftone {
  constructor() {
    this.cov = new Uint8Array(0);
    // The drift of every cell, for one scene time: tiles share cell indices, so tiles of a grid
    // reuse it.
    this.driftTime = NaN;
    this.driftBox = [0, 0, -1, -1];
    this.dx = new Float64Array(0);
    this.dy = new Float64Array(0);
  }

  /** Drift (logical px) of cells [x0, x1] × [y0, y1] at `time`; reused while the time holds. */
  #drift(time, x0, y0, x1, y1) {
    const b = this.driftBox;
    if (time === this.driftTime && x0 >= b[0] && y0 >= b[1] && x1 <= b[2] && y1 <= b[3]) return;
    if (time === this.driftTime) {
      x0 = Math.min(x0, b[0]);
      y0 = Math.min(y0, b[1]);
      x1 = Math.max(x1, b[2]);
      y1 = Math.max(y1, b[3]);
    }
    const cols = x1 - x0 + 1;
    const rows = y1 - y0 + 1;
    if (this.dx.length < cols * rows) {
      this.dx = new Float64Array(cols * rows * 2);
      this.dy = new Float64Array(cols * rows * 2);
    }
    // hash21 at every lattice point the noise lookups touch, then the curl per cell.
    const E = 0.35;
    const tx = time * 0.045;
    const ty = time * 0.031;
    const lx0 = Math.floor(x0 * 0.21 + tx - E) - 1;
    const ly0 = Math.floor(y0 * 0.21 + ty - E) - 1;
    const lcols = Math.floor(x1 * 0.21 + tx + E) + 3 - lx0;
    const lrows = Math.floor(y1 * 0.21 + ty + E) + 3 - ly0;
    const n = new Float64Array(lcols * lrows);
    for (let j = 0; j < lrows; j += 1) for (let i = 0; i < lcols; i += 1) n[j * lcols + i] = hash21(lx0 + i, ly0 + j);
    const noise = (x, y) => {
      const ix = Math.floor(x);
      const iy = Math.floor(y);
      const fx = x - ix;
      const fy = y - iy;
      const ux = fx * fx * (3 - 2 * fx);
      const uy = fy * fy * (3 - 2 * fy);
      const o = (iy - ly0) * lcols + (ix - lx0);
      const top = n[o] + (n[o + 1] - n[o]) * ux;
      return top + (n[o + lcols] + (n[o + lcols + 1] - n[o + lcols]) * ux - top) * uy;
    };
    for (let cy = y0; cy <= y1; cy += 1) {
      for (let cx = x0; cx <= x1; cx += 1) {
        // Curl of the slowly moving value-noise potential: coherent drift of a few px.
        const px = cx * 0.21 + tx;
        const py = cy * 0.21 + ty;
        const gx = noise(px + E, py) - noise(px - E, py);
        const gy = noise(px, py + E) - noise(px, py - E);
        const o = (cy - y0) * cols + (cx - x0);
        this.dx[o] = (gy / (2 * E)) * 1.3;
        this.dy[o] = (-gx / (2 * E)) * 1.3;
      }
    }
    this.driftTime = time;
    this.driftBox = [x0, y0, x1, y1];
  }

  /**
   * Draw tile `d` into `out` (packed pixels, `W` per row, the tile's own box): `d.ox`, `d.oy` its
   * device-pixel origin on the canvas, `d.W` × `d.H` its device size, `d.s` the pixel ratio,
   * `d.x`, `d.y`, `d.w`, `d.h` its logical rect, `d.pitch` (logical), `d.front`, `d.time`,
   * `d.motion`, and `d.preview` (PreviewLevels or null) with `d.level`, `d.crop` and `d.veil`.
   * `d.rows` is the tile's own store for continuous-image rows, kept while those inputs hold, and
   * `d.image` (optional) makes them.
   * Returns the first row that is pure continuous image; rows from there on are not written.
   */
  draw(out, d) {
    const { ox, oy, W, H, s } = d;
    const P = Math.max(d.pitch, 1);
    const front = d.front;
    const frontY = d.h * (1 - front);
    // Device column i and row j have logical centres lx = (ox + i + 0.5) / s − x, ly likewise.
    const rows = Math.min(H, Math.max(0, Math.ceil((frontY + 16 + d.y) * s - oy - 0.5)));
    if (rows === 0) return 0;
    out.fill(COMPARTMENT_PX, 0, W * rows);
    if (this.cov.length < W * rows) this.cov = new Uint8Array(W * H);
    const cov = this.cov;
    cov.fill(0, 0, W * rows);

    // Cells whose 3 × 3 neighbourhood reaches the pixels of these rows.
    const cx0 = Math.floor(((ox + 0.5) / s - d.x) / P) - 1;
    const cx1 = Math.floor(((ox + W - 0.5) / s - d.x) / P) + 1;
    const cy0 = Math.floor(((oy + 0.5) / s - d.y) / P) - 1;
    const cy1 = Math.floor(((oy + rows - 0.5) / s - d.y) / P) + 1;
    const motion = d.motion;
    if (motion) this.#drift(d.time, cx0, cy0, cx1, cy1);
    const [bx0, by0, bx1] = this.driftBox;
    const bcols = bx1 - bx0 + 1;
    const dxs = this.dx;
    const dys = this.dy;
    // The preview level the dots sample (one bilinear tap at their centres, graded).
    const level = d.preview ? d.preview.levels[d.level] : null;
    const lw = level ? level.width : 1;
    const lh = level ? level.height : 1;
    const luma = level ? level.luma : null;
    const size = d.preview ? Math.max(1, d.preview.edge >> d.level) : 1;
    const [u0, v0, us, vs] = d.crop;
    const veil = d.veil;
    const nearOn = front >= 0.001;
    const c0 = COMPARTMENT[0];
    const c2 = COMPARTMENT[2];
    for (let cy = cy0; cy <= cy1; cy += 1) {
      // Rows whose own cell is cy − 1 … cy + 1.
      const jLo = Math.max(0, Math.ceil(((cy - 1) * P + d.y) * s - oy - 0.5));
      const jHi = Math.min(rows, Math.ceil(((cy + 2) * P + d.y) * s - oy - 0.5));
      if (jLo >= jHi) continue;
      for (let cx = cx0; cx <= cx1; cx += 1) {
        const o = (cy - by0) * bcols + (cx - bx0);
        const ccx = (cx + 0.5) * P + (motion ? dxs[o] : 0);
        const ccy = (cy + 0.5) * P + (motion ? dys[o] : 0);
        let lum = NO_PREVIEW;
        if (luma) {
          const u = u0 + Math.min(1, Math.max(0, ccx / d.w)) * us;
          const v = v0 + Math.min(1, Math.max(0, ccy / d.h)) * vs;
          const x = Math.min(lw - 1, Math.max(0, u * size - 0.5));
          const y = Math.min(lh - 1, Math.max(0, v * size - 0.5));
          const xa = Math.floor(x);
          const ya = Math.floor(y);
          const xb = xa + 1 < lw ? xa + 1 : xa;
          const rowA = ya * lw;
          const rowB = (ya + 1 < lh ? ya + 1 : ya) * lw;
          const top = luma[rowA + xa] + (luma[rowA + xb] - luma[rowA + xa]) * (x - xa);
          const bottom = luma[rowB + xa] + (luma[rowB + xb] - luma[rowB + xa]) * (x - xa);
          const g = ((top + (bottom - top) * (y - ya)) / 255) * veil;
          lum = g + (g * g * (3 - 2 * g) - g) * 0.25;
        }
        const below = smooth(0, 9, ccy - frontY);
        const near = nearOn && ccy <= frontY ? 1 - smooth(0, 6, frontY - ccy) : 0;
        const r = Math.sqrt(lum) * 0.48 * P * (1 - below) + 0.75 * P * below;
        const faint = Math.min(1, lum * 0.55 * (1 + 0.6 * near));
        const grey = (faint + (lum - faint) * below) * 255;
        // In device pixels: coverage is clamp(R + 0.5 − distance) for the disc of radius R about
        // (CX, CY), measured from pixel indices (pixel i's centre is at i + 0.5).
        const R = r * s;
        const outer = R + 0.5;
        const outer2 = outer * outer;
        const inner2 = R > 0.5 ? (R - 0.5) * (R - 0.5) : -1;
        const CX = (ccx + d.x) * s - ox - 0.5;
        const CY = (ccy + d.y) * s - oy - 0.5;
        // Columns whose own cell is cx − 1 … cx + 1, inside the disc's box.
        const i0 = Math.max(0, Math.ceil(((cx - 1) * P + d.x) * s - ox - 0.5), Math.floor(CX - outer) + 1);
        const i1 = Math.min(W, Math.ceil(((cx + 2) * P + d.x) * s - ox - 0.5), Math.ceil(CX + outer));
        const j0 = Math.max(jLo, Math.floor(CY - outer) + 1);
        const j1 = Math.min(jHi, Math.ceil(CY + outer));
        if (i0 >= i1 || j0 >= j1) continue;
        // Grey at coverage c8 / 255, as a rounding offset plus a slope per coverage step.
        const ga = (grey - c0) / 255;
        const gb = (grey - c2) / 255;
        const g = Math.round(grey);
        const full = pack(g, g, g);
        for (let j = j0; j < j1; j += 1) {
          const ey = j - CY;
          const ey2 = ey * ey;
          if (ey2 >= outer2) continue;
          const row = j * W;
          for (let i = i0; i < i1; i += 1) {
            const ex = i - CX;
            const d2 = ex * ex + ey2;
            if (d2 >= outer2) continue;
            const p = row + i;
            // Within R − 0.5 of the centre the pixel is fully covered; only the rim needs a root.
            if (d2 <= inner2) {
              if (cov[p] !== 255) {
                cov[p] = 255;
                out[p] = full;
              }
              continue;
            }
            const c = outer - Math.sqrt(d2);
            const c8 = c >= 1 ? 255 : Math.floor(c * 255 + 0.5);
            if (c8 <= cov[p]) continue;
            cov[p] = c8;
            const v = Math.floor(c0 + 0.5 + ga * c8);
            out[p] = pack(v, v, Math.floor(c2 + 0.5 + gb * c8));
          }
        }
      }
    }

    // The dots resolve into the continuous image from 4 to 16 px below the front. Its rows come
    // from `d.image(values, j0, j1)` (the renderer scales them like the image below the band, so
    // the two meet without a seam), or else from tiles.wgsl `image_box` here; either way each
    // row is made once per tile and kept, since the band moves a few rows a frame.
    const lyOf = (j) => (oy + j + 0.5) / s - d.y;
    const bandFrom = Math.max(0, Math.ceil((frontY + 4 + d.y) * s - oy - 0.5));
    const store = d.rows;
    if (store.values?.length !== W * H) {
      store.values = new Float32Array(W * H);
      store.done = new Uint8Array(H);
    }
    const values = store.values;
    for (let j = bandFrom; j < rows; ) {
      if (store.done[j]) {
        j += 1;
        continue;
      }
      let k = j;
      while (k < rows && !store.done[k]) k += 1;
      if (d.image) d.image(values, j, k);
      else imageBox(values, d, j, k);
      store.done.fill(1, j, k);
      j = k;
    }
    for (let j = bandFrom; j < rows; j += 1) {
      const m = smooth(4, 16, lyOf(j) - frontY);
      if (m <= 0) continue;
      const row = j * W;
      for (let i = 0; i < W; i += 1) {
        const g = values[row + i];
        const p = out[row + i];
        out[row + i] = pack(Math.round(red(p) + (g - red(p)) * m), Math.round(green(p) + (g - green(p)) * m), Math.round(blue(p) + (g - blue(p)) * m));
      }
    }
    // The front: a 1 device-pixel primary-ink line at 0.35.
    if (front >= 0.001 && front <= 0.999) {
      const line = (Math.floor(frontY * s) + 0.5) / s;
      for (let j = 0; j < rows; j += 1) {
        const a = 0.35 * Math.min(1, Math.max(0, 1 - Math.abs(lyOf(j) - line) * s));
        if (a <= 0) continue;
        const row = j * W;
        for (let i = 0; i < W; i += 1) {
          const p = out[row + i];
          out[row + i] = pack(Math.round(red(p) + (INK[0] - red(p)) * a), Math.round(green(p) + (INK[1] - green(p)) * a), Math.round(blue(p) + (INK[2] - blue(p)) * a));
        }
      }
    }
    return rows;
  }
}

/** Per-square folds survive a change in lighting. Damage is collected on 64 px blocks. */
export class MosaicLayer {
  constructor() {
    this.width = 0;
    this.height = 0;
    this.pixels = new Uint32Array(0);
    this.words = new Uint32Array(0); // last band records, to tell layout and colour changes apart
    this.bands = [];
    this.squares = 0;
    this.count = 0;
    this.orderVersion = -1;
    this.squareOf = new Uint32Array(0); // cell index → square
    // Per square: the fold (FOLD_* kind, finished fraction, first hash, mean savings or −1 for
    // Optimal, highest decay) and what was last painted (colour and kind).
    this.kind = new Uint8Array(0);
    this.frac = new Float32Array(0);
    this.hash = new Float32Array(0);
    this.saved = new Float32Array(0);
    this.decay = new Uint8Array(0);
    this.colour = new Uint32Array(0);
    this.paintedKind = new Uint8Array(0);
    this.animated = new Set();
    this.stamp = new Uint32Array(0);
    this.stampNo = 0;
    this.time = 0;
    this.blocksX = 0;
    this.blocks = new Uint8Array(0);
    this.dirtyBlocks = 0;
    this.motion = -1;
    this.dpr = 1;
    this.hair = 1;
  }

  /**
   * Take this frame's band records. Returns 'layout' when the geometry, the order or the size
   * changed (squares are re-indexed and refolded), 'look' when only colours did (tint, dimming,
   * lift, motion), or '' when the last frame's pixels still hold.
   */
  sync(m, pw, ph, dpr, hair, count, order, orderVersion, motion) {
    const words = new Uint32Array(m.bands, 0, m.bandCount * BAND_WORDS);
    let layout = pw !== this.width || ph !== this.height || dpr !== this.dpr || hair !== this.hair || count !== this.count || orderVersion !== this.orderVersion || words.length !== this.words.length;
    let look = motion !== this.motion;
    for (let i = 0; i < words.length && !layout; i += 1) {
      if (words[i] === this.words[i]) continue;
      const w = i % BAND_WORDS;
      if ((w >= 4 && w <= 7) || (w === 15 && (words[i] ^ this.words[i]) === 1)) look = true;
      else layout = true;
    }
    if (!layout && !look) return '';
    this.words = words.slice();
    this.motion = motion;
    const f = new Float32Array(m.bands, 0, m.bandCount * BAND_WORDS);
    this.bands = [];
    for (let b = 0; b < m.bandCount; b += 1) {
      const o = b * BAND_WORDS;
      const orderBit = words[o + 8] >>> 31;
      const rowMajor = orderBit === ROW_MAJOR;
      const minor = Math.max(1, words[o + 8] & 0x7fffffff);
      this.bands.push({
        x: f[o],
        y: f[o + 1],
        pitch: f[o + 2],
        end: f[o + 3],
        tint: [f[o + 4], f[o + 5], f[o + 6]],
        opacity: f[o + 7],
        order: orderBit,
        rowMajor,
        major: Math.ceil(words[o + 13] / minor),
        w: (rowMajor ? pw : f[o + 3]) - f[o],
        h: (rowMajor ? f[o + 3] : ph) - f[o + 1],
        first: words[o + 9],
        count: words[o + 10],
        k: Math.max(1, words[o + 11]),
        inst: words[o + 12],
        squares: words[o + 13],
        gutter: words[o + 14],
        lift: words[o + 15] & 1,
        start: words[o + 15] >>> 1,
      });
    }
    if (!layout) return 'look';
    this.width = pw;
    this.height = ph;
    this.dpr = dpr;
    this.hair = hair;
    this.count = count;
    this.orderVersion = orderVersion;
    if (this.pixels.length !== pw * ph) this.pixels = new Uint32Array(pw * ph);
    this.squares = this.bands.reduce((n, b) => n + b.squares, 0);
    if (this.colour.length < this.squares) {
      const n = this.squares;
      this.kind = new Uint8Array(n);
      this.frac = new Float32Array(n);
      this.hash = new Float32Array(n);
      this.saved = new Float32Array(n);
      this.decay = new Uint8Array(n);
      this.colour = new Uint32Array(n);
      this.paintedKind = new Uint8Array(n);
      this.stamp = new Uint32Array(n);
    }
    if (this.squareOf.length < count) this.squareOf = new Uint32Array(Math.max(count, 1024));
    this.squareOf.fill(NO_SQUARE, 0, count);
    for (const b of this.bands) {
      for (let p = 0; p < b.count; p += 1) {
        const cell = order[b.first + p];
        if (cell < count) this.squareOf[cell] = b.inst + Math.floor(p / b.k);
      }
    }
    this.blocksX = Math.ceil(pw / BLOCK);
    this.blocks = new Uint8Array(this.blocksX * Math.ceil(ph / BLOCK));
    return 'layout';
  }

  #band(q) {
    const bands = this.bands;
    let lo = 0;
    let hi = bands.length - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (bands[mid].inst <= q) lo = mid;
      else hi = mid - 1;
    }
    return bands[lo];
  }

  /** Square `q`'s band, device-pixel origin and cell size (layout.squareRect). */
  rect(q) {
    const b = this.#band(q);
    const r = squareRect(b, q - b.inst);
    const innerW = r.x + r.w < b.w ? Math.max(1, r.w - b.gutter) : r.w;
    const innerH = r.y + r.h < b.h ? Math.max(1, r.h - b.gutter) : r.h;
    return { band: b, x: r.x + b.x, y: r.y + b.y, w: r.w, h: r.h, innerW, innerH };
  }

  /** Repaint every square: refolded from the cells when `cells` is given, else recoloured. */
  paintAll(cells, order, time) {
    this.pixels.fill(CANVAS_PX);
    this.animated.clear();
    this.time = this.motion ? time : 0;
    for (let q = 0; q < this.squares; q += 1) {
      if (cells) this.#fold(q, cells, order);
      this.#paint(q, true);
    }
    this.blocks.fill(1);
    this.dirtyBlocks = this.blocks.length;
  }

  /** Refold cells in dirty ranges. Update the active shimmer only when its clock advanced. */
  update(cells, order, ranges, time) {
    this.stampNo = (this.stampNo + 1) >>> 0 || 1;
    const stamp = this.stamp;
    const no = this.stampNo;
    const squareOf = this.squareOf;
    const moving = this.motion && this.time !== time;
    this.time = this.motion ? time : 0;
    for (let r = 0; r < ranges.length; r += 2) {
      const to = Math.min(ranges[r + 1], this.count);
      for (let c = ranges[r]; c < to; c += 1) {
        const q = squareOf[c];
        if (q === NO_SQUARE || stamp[q] === no) continue;
        stamp[q] = no;
        this.#fold(q, cells, order);
        this.#paint(q, false);
      }
    }
    if (moving) {
      for (const q of this.animated) {
        if (stamp[q] !== no) this.#paint(q, false);
      }
    }
  }

  #damage(x0, y0, x1, y1) {
    const rows = this.blocks.length / this.blocksX;
    const bx0 = Math.max(0, Math.floor(x0 / BLOCK));
    const by0 = Math.max(0, Math.floor(y0 / BLOCK));
    const bx1 = Math.min(this.blocksX - 1, Math.floor((x1 - 1) / BLOCK));
    const by1 = Math.min(rows - 1, Math.floor((y1 - 1) / BLOCK));
    for (let by = by0; by <= by1; by += 1) {
      for (let bx = bx0; bx <= bx1; bx += 1) {
        const i = by * this.blocksX + bx;
        if (this.blocks[i]) continue;
        this.blocks[i] = 1;
        this.dirtyBlocks += 1;
      }
    }
  }

  /** `fn(x, y, w, h)` for every row run of damaged blocks (or once for the whole layer), then forget them. */
  takeDamage(fn) {
    if (this.dirtyBlocks === 0) return;
    const rows = this.blocks.length / this.blocksX;
    if (this.dirtyBlocks * 2 > this.blocks.length) {
      fn(0, 0, this.width, this.height);
    } else {
      for (let by = 0; by < rows; by += 1) {
        let bx = 0;
        while (bx < this.blocksX) {
          if (!this.blocks[by * this.blocksX + bx]) {
            bx += 1;
            continue;
          }
          const start = bx;
          while (bx < this.blocksX && this.blocks[by * this.blocksX + bx]) bx += 1;
          const x = start * BLOCK;
          const y = by * BLOCK;
          fn(x, y, Math.min(this.width, bx * BLOCK) - x, Math.min(this.height, y + BLOCK) - y);
        }
      }
    }
    this.blocks.fill(0);
    this.dirtyBlocks = 0;
  }

  /** Fold the files of square `q` exactly as mosaic.wgsl does. */
  #fold(q, cells, order) {
    const band = this.#band(q);
    const start = (q - band.inst) * band.k;
    const end = Math.min(start + band.k, band.count);
    let active = 0;
    let finished = 0;
    let errors = 0;
    let savedSum = 0;
    let savedN = 0;
    let decay = 0;
    let hash = 0;
    for (let c = start; c < end; c += 1) {
      const v = cells[order[band.first + c]];
      const state = (v >>> 8) & 3;
      const value = (v >>> 11) & 0xff;
      if (c === start) hash = (v >>> 19) & 0xff;
      const dv = v >>> 27;
      if (dv > decay) decay = dv;
      if (state === 1) {
        active += 1;
      } else if (state === 2) {
        finished += 1;
        savedSum += value < 100 ? value : 100;
        savedN += 1;
      } else if (state === 3) {
        finished += 1;
        if (value === 255) errors += 1;
      }
    }
    const n = Math.max(1, end - start);
    this.hash[q] = hash / 255;
    this.frac[q] = Math.floor(finished * 255 / n) / 255;
    this.decay[q] = decay;
    this.saved[q] = savedN > 0 ? Math.floor(savedSum / savedN) / 100 : -1;
    this.kind[q] = active > 0 ? FOLD_ACTIVE : finished > 0 && errors * 2 > finished ? FOLD_ERROR : finished > 0 ? FOLD_DONE : FOLD_QUEUED;
  }

  /** Square `q`'s colour from its fold and its band's look; its pixels when they changed. */
  #paint(q, fresh) {
    const { band, x, y, w, h, innerW, innerH } = this.rect(q);
    const kind = this.kind[q];
    const frac = this.frac[q];
    const hash = this.hash[q];
    let r = COMPARTMENT[0] / 255;
    let g = COMPARTMENT[1] / 255;
    let b = COMPARTMENT[2] / 255;
    if (kind === FOLD_ACTIVE) {
      const shimmer = this.motion ? 0.91 + 0.09 * Math.sin(15.70796 * this.time + 6.2831853 * hash) : 1;
      r = g = b = (FRONTIER / 255) * shimmer;
    } else if (kind === FOLD_ERROR) {
      r += (HAIR1[0] / 255 - r) * frac;
      g += (HAIR1[1] / 255 - g) * frac;
      b += (HAIR1[2] / 255 - b) * frac;
    } else if (kind === FOLD_DONE) {
      // The tint carries the file's first hash and savings.
      const saved = this.saved[q];
      const lift = (saved >= 0 ? 1.5 * (0.62 + 0.55 * hash) * (1 + 0.22 * saved) : 0.9) * (1 + 0.25 * band.lift);
      r += (Math.min(1, band.tint[0] * lift) - r) * frac;
      g += (Math.min(1, band.tint[1] * lift) - g) * frac;
      b += (Math.min(1, band.tint[2] * lift) - b) * frac;
    }
    if (this.motion && kind === FOLD_ACTIVE) this.animated.add(q);
    else this.animated.delete(q);
    const pulse = this.motion ? 0.5 * this.decay[q] / 31 : 0;
    const op = band.opacity;
    const blend = (c, base) => Math.round(base * (1 - op) + 255 * Math.min(1, c + pulse) * op);
    const fill = pack(blend(r, CANVAS[0]), blend(g, CANVAS[1]), blend(b, CANVAS[2]));
    if (!fresh && this.colour[q] === fill && this.paintedKind[q] === kind) return;
    this.colour[q] = fill;
    this.paintedKind[q] = kind;
    if (!fresh) this.#damage(x, y, x + w, y + h);

    const pw = this.width;
    const px = this.pixels;
    const seam = kind === FOLD_QUEUED && band.gutter > 0
      ? pack(...CANVAS.map((c, i) => Math.round(c + (HAIR1[i] - c) * op)))
      : CANVAS_PX;
    const right = x + w;
    const bottom = y + h;
    for (let yy = y; yy < y + innerH; yy += 1) {
      const row = yy * pw;
      px.fill(fill, row + x, row + x + innerW);
      if (w !== innerW) px.fill(seam, row + x + innerW, row + right);
    }
    for (let yy = y + innerH; yy < bottom; yy += 1) px.fill(seam, yy * pw + x, yy * pw + right);
    if (kind === FOLD_ERROR && Math.min(innerW, innerH) >= 6 * this.dpr) {
      // A hairline_2 anti-diagonal from the top-right corner: coverage clamp(0.5 + 0.5·hair − d)
      // at distance d from the pixel centre.
      const cr = red(fill);
      const cg = green(fill);
      const cb = blue(fill);
      const norm = Math.hypot(innerW, innerH);
      const reach = Math.ceil((0.5 + 0.5 * this.hair) * norm / innerH);
      for (let j = 0; j < innerH; j += 1) {
        const intersection = innerW * (1 - (j + 0.5) / innerH);
        for (let o = -reach; o <= reach; o += 1) {
          const i = Math.floor(intersection) + o;
          const m = Math.min(1, 0.5 + 0.5 * this.hair - Math.abs(i + 0.5 - intersection) * innerH / norm);
          const xx = x + i;
          const yy = y + j;
          if (m <= 0 || i < 0 || i >= innerW) continue;
          px[yy * pw + xx] = pack(Math.round(cr + (HAIR2[0] - cr) * m), Math.round(cg + (HAIR2[1] - cg) * m), Math.round(cb + (HAIR2[2] - cb) * m));
        }
      }
    }
  }
}

// Precompute a 5 × 5 dot across the repeating band in tiles.wgsl activity(). One small
// layer is reused for every active tile. No canvas readback or per-pixel colour arithmetic.
class Activity {
  constructor() {
    this.canvas = document.createElement('canvas');
    this.ctx = this.canvas.getContext('2d');
    this.table = new Uint32Array(25 * 256);
    for (let p = 0; p < 25; p += 1) {
      const r = Math.hypot((p % 5) - 2, Math.floor(p / 5) - 2);
      const dot = Math.max(0, Math.min(1, 1.7 - r));
      for (let i = 0; i < 256; i += 1) {
        const d = Math.min(i, 256 - i) / (256 * 0.255);
        const band = Math.max(0, 1 - d * d) ** 2;
        this.table[p * 256 + i] = pack(140, 147, 157, Math.round(255 * band * (0.035 + 0.29 * dot)));
      }
    }
  }

  draw(ctx, { w, h, index, appear }, time) {
    const width = Math.ceil(w);
    const height = Math.ceil(h);
    if (!this.frame || this.canvas.width < width || this.canvas.height < height) {
      this.canvas.width = Math.max(this.canvas.width, Math.ceil(width / 64) * 64);
      this.canvas.height = Math.max(this.canvas.height, Math.ceil(height / 64) * 64);
      this.frame = new ImageData(this.canvas.width, this.canvas.height);
      this.pixels = new Uint32Array(this.frame.data.buffer);
    }
    const phase = (time / 2.4 + ((index * 37) % 61) / 61) % 1;
    const dx = (256 * 0.72) / w;
    const dy = (256 * 0.28) / h;
    const start = 256 * (1 - phase) + (dx + dy) / 2;
    const stride = this.frame.width;
    const { table, pixels } = this;
    for (let y = 0; y < height; y += 1) {
      let u = start + y * dy;
      const row = y * stride;
      const stamp = (y % 5) * 5;
      for (let x = 0; x < width; x += 1) {
        pixels[row + x] = table[(stamp + (x % 5)) * 256 + (u & 255)];
        u += dx;
      }
    }
    this.ctx.putImageData(this.frame, 0, 0, 0, 0, width, height);
    ctx.globalAlpha = appear;
    ctx.drawImage(this.canvas, 0, 0, w, h, 0, 0, w, h);
    ctx.globalAlpha = 1;
  }
}

export class CanvasRenderer {
  constructor(canvas) {
    this.kind = 'canvas2d';
    this.canvas = canvas;
    this.ctx = canvas.getContext('2d', { alpha: false });
    if (!this.ctx) throw new Error('no 2D canvas context');
    this.size = [1, 1];
    this.dpr = 1;
    this.previews = new Array(SLOTS).fill(null); // PreviewLevels per atlas slot
    this.graded = new Array(SLOTS).fill(null); // { veil, levels }: per slot, a graded canvas per level
    this.previewVersion = 0; // tiles' kept image rows hold while no preview changed
    this.peaks = new Array(SLOTS).fill(null);
    this.cells = null;
    this.count = 0;
    this.order = null;
    this.orderVersion = 0;
    this.dirty = [];
    this.mosaic = new MosaicLayer();
    this.mosaicImage = null;
    this.halftone = new Halftone();
    this.tileCache = new Map(); // tile index → { key, frame (halftone ImageData), imageFrom, rows (band image) }
    this.prevTiles = new Uint32Array(0);
    this.prevCount = -1;
    this.prevHover = '';
    this.prevHair = 0;
    this.prevMotion = -1;
    this.mode = '';
    this.frame = [0, 0];
    this.fieldShown = false;
    this.redrawAll = true;
    this.strip = null; // canvas the band's image rows are scaled on
    this.lost = null;
    this.repaint = null; // set by the stage: asks for a frame
    // A 2D canvas the browser dropped (memory pressure, GPU process loss) comes back blank.
    canvas.addEventListener('contextrestored', () => {
      this.redrawAll = true;
      this.repaint?.();
    });
    this.previewEdge = 0; // crops are normalized to this edge, like the WebGPU atlas layers
  }

  setPreviewEdge(edge) {
    if (edge === this.previewEdge) return;
    this.previewEdge = edge;
    this.previews.fill(null);
    this.graded.fill(null);
    this.tileCache.clear();
    this.redrawAll = true;
  }

  get previewSlots() {
    return SLOTS;
  }

  get peakSlots() {
    return SLOTS;
  }

  resize(width, height, dpr) {
    this.size = [width, height];
    this.dpr = dpr;
    this.redrawAll = true;
  }

  setPreview(slot, luma, width, height) {
    const edge = this.previewEdge;
    if (slot >= SLOTS || edge === 0 || width > edge || height > edge) return;
    this.previews[slot] = new PreviewLevels(luma, width, height, edge);
    this.previewVersion += 1;
    this.graded[slot] = null;
    this.redrawAll = true;
  }

  setPeaks(slot, peaks) {
    if (slot < SLOTS) this.peaks[slot] = peaks;
    this.redrawAll = true;
  }

  setCells(cells, count, from, to, order) {
    this.cells = cells;
    this.count = count;
    if (order) {
      this.order = order;
      this.orderVersion += 1;
    }
    if (to > from) this.dirty.push(from, to);
  }

  render(scene) {
    const [w, h] = this.size;
    if (!(w >= 1 && h >= 1)) return;
    // The stage sizes the backing store; a resize redraws everything.
    const { width: pw, height: ph } = this.canvas;
    const ctx = this.ctx;
    const mosaic = scene.mosaic && scene.mosaic.squares > 0 && this.order ? scene.mosaic : null;
    const field = scene.field && scene.field.fade > 0 ? scene.field : null;
    const mode = mosaic ? 'mosaic' : 'tiles';
    // Tiles over the mosaic are redrawn whole, since mosaic damage may cover them.
    const damage = this.#tileDamage(scene);
    const tiles = mosaic && scene.tileCount > 0 ? null : damage;
    // The field draws over everything with alpha, so frames with it (and the one after) are whole.
    const full = this.redrawAll || pw !== this.frame[0] || ph !== this.frame[1] || mode !== this.mode || field !== null || this.fieldShown || tiles === null;
    this.redrawAll = false;
    this.frame = [pw, ph];
    this.mode = mode;
    this.fieldShown = field !== null;
    ctx.setTransform(1, 0, 0, 1, 0, 0);
    if (mosaic) {
      this.#mosaic(scene, mosaic, pw, ph, full);
    } else {
      this.dirty.length = 0;
      if (full) {
        ctx.fillStyle = css.canvas;
        ctx.fillRect(0, 0, pw, ph);
      }
    }
    if (scene.tileCount > 0) this.#tiles(scene, full ? null : tiles);
    else this.tileCache.clear();
    ctx.setTransform(1, 0, 0, 1, 0, 0);
    if (field) this.#field(field);
  }

  // ---- mosaic ---------------------------------------------------------------------------

  #mosaic(scene, m, pw, ph, full) {
    const layer = this.mosaic;
    const change = layer.sync(m, pw, ph, this.dpr, scene.hair, this.count, this.order, this.orderVersion, scene.motion);
    if (this.mosaicImage?.data.buffer !== layer.pixels.buffer || this.mosaicImage.width !== pw) {
      this.mosaicImage = new ImageData(new Uint8ClampedArray(layer.pixels.buffer, layer.pixels.byteOffset, pw * ph * 4), pw, ph);
    }
    if (change === 'layout') {
      layer.paintAll(this.cells, this.order, scene.time);
    } else {
      layer.update(this.cells, this.order, this.dirty, scene.time);
      if (change === 'look') layer.paintAll(null, this.order, scene.time);
    }
    this.dirty.length = 0;
    const ctx = this.ctx;
    if (full) {
      layer.takeDamage(() => {});
      ctx.putImageData(this.mosaicImage, 0, 0);
    } else {
      layer.takeDamage((x, y, w, h) => ctx.putImageData(this.mosaicImage, 0, 0, x, y, w, h));
    }
    const hair = scene.hair;
    // 1 px hairline_1 separators at every band boundary.
    ctx.fillStyle = css.hair1;
    for (let b = 1; b < layer.bands.length; b += 1) {
      const band = layer.bands[b];
      if (band.rowMajor) ctx.fillRect(0, band.start, pw, hair);
      else ctx.fillRect(band.start, 0, hair, ph);
    }
  }

  // ---- field ----------------------------------------------------------------------------

  /** The dot field exactly as field.wgsl defines it, one arc per lit lattice dot (device px). */
  #field(F) {
    const ctx = this.ctx;
    const [cx, cy] = F.center;
    const [rx, ry] = F.radii;
    const pitch = F.pitch;
    const s = 1 - F.gather;
    const phase = F.time / 7;
    const quads = [F.quad0, F.quad1].filter(Boolean);
    const seen = new Set();
    ctx.fillStyle = css.ink;
    for (const [qx0, qy0, qx1, qy1] of quads) {
      // Lattice indices whose gathered dot lands inside this quad.
      const i0 = Math.floor((qx0 - cx) / s / pitch) - 1;
      const i1 = Math.ceil((qx1 - cx) / s / pitch) + 1;
      const j0 = Math.floor((qy0 - cy) / s / pitch) - 1;
      const j1 = Math.ceil((qy1 - cy) / s / pitch) + 1;
      for (let j = j0; j <= j1; j += 1) {
        for (let i = i0; i <= i1; i += 1) {
          const key = i * 65536 + j;
          if (seen.has(key)) continue;
          const px = cx + i * pitch * s;
          const py = cy + j * pitch * s;
          if (px < qx0 - pitch || px > qx1 + pitch || py < qy0 - pitch || py > qy1 + pitch) continue;
          seen.add(key);
          const e = Math.hypot((i * pitch) / Math.max(rx, 1), (j * pitch) / Math.max(ry, 1));
          let mask = 1 - smooth(0.45, 0.9, e);
          if (F.motion > 0.5) mask *= 1 + 0.1 * (2 * vnoise(i * 0.09 + phase, j * 0.09 + phase * 0.61) - 1);
          const lens = (1 - smooth(0, 150 * F.scale, Math.hypot(px - F.pointer[0], py - F.pointer[1]))) * F.lens;
          let alpha = (F.alpha * mask + 0.22 * lens) * Math.min(1, Math.max(0, (F.intro * 1.3 - e) / 0.3));
          if (F.knockout) alpha *= smooth(F.knockLo, F.knockHi, knockoutDistance(F.knockout, px / F.scale - F.kOffset[0], py / F.scale - F.kOffset[1]));
          alpha *= F.fade;
          if (alpha < 0.004) continue;
          ctx.globalAlpha = Math.min(1, alpha);
          ctx.beginPath();
          ctx.arc(px, py, F.radius + 0.45 * F.scale * lens, 0, 6.2832);
          ctx.fill();
        }
      }
    }
    ctx.globalAlpha = 1;
  }

  // ---- tiles ----------------------------------------------------------------------------

  /**
   * Which tiles this frame must draw: a list of indices, or null when the whole canvas redraws
   * (a tile moved or resized, the count, hover or hairline changed). A tile is drawn when its
   * record changed, its halftone drifts or its activity sweep is visible.
   */
  #tileDamage(scene) {
    const n = scene.tileCount;
    const u = new Uint32Array(scene.tiles, 0, n * TILE_FLOATS);
    const f = new Float32Array(scene.tiles, 0, n * TILE_FLOATS);
    const hv = scene.hoverRect;
    const hover = hv && hv.w > 0 ? `${hv.x},${hv.y},${hv.w},${hv.h}` : '';
    let whole = n !== this.prevCount || hover !== this.prevHover || scene.hair !== this.prevHair || scene.motion !== this.prevMotion;
    const list = [];
    for (let i = 0; i < n && !whole; i += 1) {
      const o = i * TILE_FLOATS;
      let changed = false;
      for (let w = 0; w < TILE_FLOATS; w += 1) {
        if (u[o + w] === this.prevTiles[o + w]) continue;
        if (w < 4) whole = true;
        changed = true;
      }
      const drifting = scene.motion && u[o + 24] === KIND_VISUAL && f[o + 15] > 0 && u[o + 25] !== T_QUEUED;
      if (changed || drifting || showActivity(scene.motion, u[o + 25], f[o + 2], f[o + 3])) list.push(i);
    }
    if (this.prevTiles.length < u.length) this.prevTiles = new Uint32Array(u.length * 2);
    this.prevTiles.set(u);
    this.prevCount = n;
    this.prevHover = hover;
    this.prevHair = scene.hair;
    this.prevMotion = scene.motion;
    return whole ? null : list;
  }

  /** Draw every tile (`list` null) or only the listed ones. */
  #tiles(scene, list) {
    const f = new Float32Array(scene.tiles, 0, scene.tileCount * TILE_FLOATS);
    const u = new Uint32Array(scene.tiles, 0, scene.tileCount * TILE_FLOATS);
    const ctx = this.ctx;
    const draw = (i) => {
      const o = i * TILE_FLOATS;
      const t = {
        index: i,
        x: f[o],
        y: f[o + 1],
        w: f[o + 2],
        h: f[o + 3],
        crop: [f[o + 4], f[o + 5], f[o + 6], f[o + 7]],
        tint: [f[o + 8], f[o + 9], f[o + 10]],
        opacity: f[o + 11],
        front: f[o + 12],
        appear: f[o + 13],
        pulse: f[o + 14],
        develop: f[o + 15],
        veil: f[o + 16],
        seed: f[o + 17],
        aspect: f[o + 18],
        frame: f[o + 19],
        pip: f[o + 20],
        focus: f[o + 21],
        seams: f[o + 22],
        label: f[o + 23],
        kind: u[o + 24],
        state: u[o + 25],
        activity: showActivity(scene.motion, u[o + 25], f[o + 2], f[o + 3]),
        layer: u[o + 26],
        peaks: u[o + 27],
      };
      ctx.setTransform(this.dpr, 0, 0, this.dpr, 0, 0);
      ctx.save();
      ctx.beginPath();
      ctx.rect(t.x, t.y, t.w, t.h);
      ctx.clip();
      this.#surface(t, scene);
      ctx.translate(t.x, t.y);
      this.#marks(t, scene);
      ctx.restore();
    };
    if (list) {
      for (const i of list) draw(i);
    } else {
      for (const entry of this.tileCache.values()) entry.imageFrom = Infinity;
      for (let i = 0; i < scene.tileCount; i += 1) draw(i);
      for (const i of this.tileCache.keys()) if (i >= scene.tileCount) this.tileCache.delete(i);
    }
  }

  /** Everything over the surface: error diagonal, pulse, pip, dimming, seams, frame, focus. */
  #marks(t, scene) {
    const ctx = this.ctx;
    if (t.activity) {
      this.activity ??= new Activity();
      this.activity.draw(ctx, t, scene.time);
    }
    if (t.state === T_ERROR) this.#line(0, 0, t.w, t.h, css.hair3);
    if (t.pulse > 0) {
      ctx.fillStyle = `rgba(255,255,255,${0.06 * t.pulse})`;
      ctx.fillRect(0, 0, t.w, t.h);
    }
    if (t.pip > 0) {
      // 3 px across, centred at (right − 11, top + 12).
      ctx.fillStyle = '#FAFAFA';
      ctx.beginPath();
      ctx.arc(t.w - 11, 12, 1.5, 0, 6.2832);
      ctx.fill();
    }
    if (t.opacity < 1) {
      ctx.fillStyle = `rgba(20,20,21,${1 - t.opacity})`;
      ctx.fillRect(0, 0, t.w, t.h);
    }
    const px = scene.hair / this.dpr; // whole device pixels, as the GPU path
    const seams = Math.round(t.seams);
    const hv = scene.hoverRect;
    // Seams within a hairline of the hovered tile light to hairline_2 (tiles.wgsl).
    const seam = (x0, y0, w, h) => {
      ctx.fillStyle = css.hair1;
      ctx.fillRect(x0, y0, w, h);
      if (!hv || !(hv.w > 0)) return;
      const lx0 = Math.max(x0, hv.x - px - t.x);
      const ly0 = Math.max(y0, hv.y - px - t.y);
      const lx1 = Math.min(x0 + w, hv.x + hv.w + px - t.x);
      const ly1 = Math.min(y0 + h, hv.y + hv.h + px - t.y);
      if (lx1 <= lx0 || ly1 <= ly0) return;
      ctx.fillStyle = css.hair2;
      ctx.fillRect(lx0, ly0, lx1 - lx0, ly1 - ly0);
    };
    if (seams & 1) seam(t.w - px, 0, px, t.h);
    if (seams & 2) seam(0, t.h - px, t.w, px);
    if (t.frame > 0) {
      ctx.globalAlpha = t.frame;
      ctx.strokeStyle = css.ink;
      ctx.lineWidth = px;
      ctx.strokeRect(px / 2, px / 2, t.w - px, t.h - px);
      ctx.globalAlpha = 1;
    }
    if (t.focus > 0) {
      ctx.fillStyle = css.ink;
      ctx.fillRect(0, t.h - px, t.w, px);
    }
  }

  #line(x0, y0, x1, y1, color) {
    const ctx = this.ctx;
    ctx.strokeStyle = color;
    ctx.lineWidth = 1 / this.dpr;
    ctx.beginPath();
    ctx.moveTo(x0, y0);
    ctx.lineTo(x1, y1);
    ctx.stroke();
  }

  /** The tile's device-pixel box on the canvas. */
  #box(t) {
    const d = this.dpr;
    const ox = Math.round(t.x * d);
    const oy = Math.round(t.y * d);
    return { ox, oy, W: Math.max(0, Math.round((t.x + t.w) * d) - ox), H: Math.max(0, Math.round((t.y + t.h) * d) - oy) };
  }

  #surface(t, scene) {
    const ctx = this.ctx;
    const { w, h } = t;
    if (t.state !== T_QUEUED && t.kind === KIND_VISUAL && (t.develop > 0 || (t.state !== T_ACTIVE && t.layer !== NONE && this.previews[t.layer]))) {
      this.#pixels(t, scene);
      return;
    }
    // Vector surfaces fade in over the canvas colour (the canvas may hold last frame's tile).
    if (t.appear < 1) {
      ctx.fillStyle = css.canvas;
      ctx.fillRect(t.x, t.y, w, h);
    }
    ctx.translate(t.x, t.y);
    ctx.globalAlpha = t.appear;
    if (t.state === T_QUEUED) {
      ctx.fillStyle = css.compartment;
      ctx.fillRect(0, 0, w, h);
    } else if (t.state === T_ACTIVE) {
      ctx.fillStyle = css.compartment;
      ctx.fillRect(0, 0, w, h);
      ctx.fillStyle = css.matte;
      ctx.fillRect(0, h * (1 - t.front), w, h * t.front);
    } else if (t.kind === KIND_VISUAL) {
      ctx.fillStyle = css.matte;
      ctx.fillRect(0, 0, w, h);
    } else {
      ctx.fillStyle = this.#tinted(t.tint);
      ctx.fillRect(0, 0, w, h);
      if (t.kind === 1) this.#doc(t);
      else if (t.kind === 2) this.#audio(t, scene.hair);
      else this.#misc(t);
    }
    ctx.globalAlpha = 1;
    ctx.translate(-t.x, -t.y);
  }

  /** Level `level` of the tile's preview graded with its veil (tiles.wgsl `graded`). */
  #gradedPreview(t, level) {
    let cached = this.graded[t.layer];
    if (cached?.veil !== t.veil) {
      cached = { veil: t.veil, levels: [] };
      this.graded[t.layer] = cached;
    }
    if (cached.levels[level]) return cached.levels[level];
    const { luma, width, height } = this.previews[t.layer].levels[level];
    const canvas = document.createElement('canvas');
    canvas.width = width;
    canvas.height = height;
    const ctx = canvas.getContext('2d');
    const img = ctx.createImageData(width, height);
    const px = new Uint32Array(img.data.buffer);
    const lut = new Uint32Array(256);
    for (let v = 0; v < 256; v += 1) {
      const g = Math.round(255 * graded(v / 255, t.veil));
      lut[v] = pack(g, g, g);
    }
    for (let i = 0; i < luma.length; i += 1) px[i] = lut[luma[i]];
    ctx.putImageData(img, 0, 0);
    cached.levels[level] = canvas;
    return canvas;
  }

  /**
   * The tile's crop of its graded preview on its device rect placed at (x, y): bilinear at the
   * level tiles.wgsl samples (`preview_level`), as the WebGPU atlas has no mipmap blending.
   */
  #drawPreview(ctx, t, x, y) {
    const level = this.previews[t.layer].levelFor(t.crop, t.w, t.h, this.dpr);
    const size = Math.max(1, this.previewEdge >> level);
    const [u0, v0, us, vs] = t.crop;
    ctx.imageSmoothingEnabled = true;
    ctx.imageSmoothingQuality = 'low';
    ctx.drawImage(this.#gradedPreview(t, level), u0 * size, v0 * size, us * size, vs * size, x, y, t.w * this.dpr, t.h * this.dpr);
  }

  /**
   * Rows [j0, j1) of the tile's continuous image (its red channel) exactly as the browser scales
   * it below the band, so the halftone resolves into the same pixels it meets.
   */
  #scaledRows(t, values, ox, oy, W, j0, j1) {
    const n = j1 - j0;
    this.strip ??= document.createElement('canvas');
    const c = this.strip;
    if (c.width < W || c.height < n) {
      c.width = Math.max(c.width, W);
      c.height = Math.max(c.height, n);
    }
    const ctx = c.getContext('2d', { willReadFrequently: true });
    const d = this.dpr;
    this.#drawPreview(ctx, t, t.x * d - ox, t.y * d - oy - j0);
    const px = ctx.getImageData(0, 0, W, n).data;
    const o = j0 * W;
    for (let k = 0; k < W * n; k += 1) values[o + k] = px[k * 4];
  }

  /**
   * A visual tile as pixels: the develop halftone, written into the tile's frame buffer and put,
   * over the continuous image, which the browser scales from the graded preview.
   */
  #pixels(t, scene) {
    const { ox, oy, W, H } = this.#box(t);
    if (W === 0 || H === 0) return;
    const preview = t.layer !== NONE ? this.previews[t.layer] : null;
    const key = `${ox},${oy},${W},${H}|${t.layer}|${t.crop.join(',')}|${t.veil}|${this.dpr}|${this.previewVersion}`;
    let entry = this.tileCache.get(t.index);
    if (entry?.key !== key) {
      const frame = entry?.frame?.width === W && entry.frame.height === H ? entry.frame : null;
      entry = { key, frame, imageFrom: Infinity, rows: {} };
      this.tileCache.set(t.index, entry);
    }
    const ctx = this.ctx;
    const fade = t.appear < 1;
    let rows = 0;
    if (t.develop > 0) {
      entry.frame ??= new ImageData(W, H);
      const out = new Uint32Array(entry.frame.data.buffer);
      const level = preview ? preview.levelFor(t.crop, t.w, t.h, this.dpr) : 0;
      const image = preview ? (values, j0, j1) => this.#scaledRows(t, values, ox, oy, W, j0, j1) : null;
      rows = this.halftone.draw(out, { ox, oy, W, H, s: this.dpr, x: t.x, y: t.y, w: t.w, h: t.h, pitch: t.develop, front: t.front, time: scene.time, motion: scene.motion, preview, level, crop: t.crop, veil: t.veil, rows: entry.rows, image });
      if (fade) {
        // Fading in over the canvas colour (putImageData does not blend).
        const a = t.appear;
        for (let i = 0; i < W * rows; i += 1) {
          const p = out[i];
          out[i] = pack(Math.round(CANVAS[0] + (red(p) - CANVAS[0]) * a), Math.round(CANVAS[1] + (green(p) - CANVAS[1]) * a), Math.round(CANVAS[2] + (blue(p) - CANVAS[2]) * a));
        }
      }
      if (rows > 0) ctx.putImageData(entry.frame, ox, oy, 0, 0, W, rows);
    }
    // Rows the canvas still holds as this tile's image from its last frame are kept, when the
    // marks drawn over them come out the same every time.
    const stable = !fade && !t.activity && this.#stableMarks(t);
    const from = stable ? Math.min(H, entry.imageFrom) : H;
    if (rows < from) {
      ctx.save();
      ctx.setTransform(1, 0, 0, 1, 0, 0);
      ctx.beginPath();
      ctx.rect(ox, oy + rows, W, from - rows);
      ctx.clip();
      if (fade) {
        ctx.fillStyle = css.canvas;
        ctx.fillRect(ox, oy + rows, W, from - rows);
        ctx.globalAlpha = t.appear;
      }
      if (preview) {
        this.#drawPreview(ctx, t, t.x * this.dpr, t.y * this.dpr);
      } else {
        ctx.fillStyle = css.noPreview;
        ctx.fillRect(ox, oy + rows, W, from - rows);
      }
      ctx.restore();
    }
    entry.imageFrom = stable ? rows : Infinity;
  }

  /**
   * Whether redrawing this tile's marks over its own last frame changes nothing: no translucent
   * overlay (pulse, dimming), no antialiased shape (error line, pip, frame), and seams on whole
   * device pixels.
   */
  #stableMarks(t) {
    const whole = (v) => Math.abs(v * this.dpr - Math.round(v * this.dpr)) < 1e-3;
    return t.pulse === 0 && t.opacity >= 1 && t.pip === 0 && t.frame === 0 && t.focus === 0 && t.state !== T_ERROR && whole(t.x) && whole(t.y) && whole(t.x + t.w) && whole(t.y + t.h);
  }

  #tinted(tint) {
    const avg = (tint[0] + tint[1] + tint[2]) / 3;
    const c = (i) => Math.round(255 * (CANVAS[i] / 255 + (tint[i] - avg) * 0.35));
    return `rgb(${c(0)},${c(1)},${c(2)})`;
  }

  /**
   * Architectural drawing of a document page (tiles.wgsl `doc_surface`): page and content-box
   * edges extended across the tile, the page frame and the content-box edges at full weight
   * inside the page, the content box's diagonals run to the tile edges, and 3-7 text rules.
   */
  #doc(t) {
    const ctx = this.ctx;
    const base = ctx.globalAlpha; // the entrance fade
    const { w, h } = t;
    const margin = Math.min(w, h) * 0.16;
    let pw = Math.max(6, w - 2 * margin);
    let ph = Math.max(6, h - 2 * margin);
    if (pw / ph > t.aspect) pw = ph * t.aspect;
    else ph = pw / t.aspect;
    const snap = (v) => (Math.floor(v * this.dpr) + 0.5) / this.dpr;
    const x0 = snap((w - pw) / 2);
    const y0 = snap((h - ph) / 2);
    const x1 = snap((w + pw) / 2);
    const y1 = snap((h + ph) / 2);
    const inset = Math.min(pw, ph) * 0.14;
    const c0x = snap(x0 + inset);
    const c0y = snap(y0 + inset);
    const c1x = snap(x1 - inset);
    const c1y = snap(y1 - inset);
    ctx.lineWidth = 1 / this.dpr;
    ctx.strokeStyle = css.hair2;
    const lines = (xs, ys, alpha) => {
      ctx.globalAlpha = base * alpha;
      ctx.beginPath();
      for (const x of xs) {
        ctx.moveTo(x, 0);
        ctx.lineTo(x, h);
      }
      for (const y of ys) {
        ctx.moveTo(0, y);
        ctx.lineTo(w, y);
      }
      ctx.stroke();
    };
    lines([x0, x1], [y0, y1], 0.55);
    lines([c0x, c1x], [c0y, c1y], 0.4);
    ctx.globalAlpha = base;
    ctx.fillStyle = this.#tinted(t.tint);
    ctx.fillRect(x0, y0, x1 - x0, y1 - y0);
    // The page frame, and the content box's edges across the page, at full weight.
    ctx.strokeRect(x0, y0, x1 - x0, y1 - y0);
    ctx.beginPath();
    for (const x of [c0x, c1x]) {
      ctx.moveTo(x, y0);
      ctx.lineTo(x, y1);
    }
    for (const y of [c0y, c1y]) {
      ctx.moveTo(x0, y);
      ctx.lineTo(x1, y);
    }
    ctx.stroke();
    // The content box's diagonals, extended to the tile edges (the clip trims them).
    const slope = (c1y - c0y) / Math.max(c1x - c0x, 1e-4);
    ctx.globalAlpha = base * 0.6;
    ctx.beginPath();
    ctx.moveTo(0, c0y - slope * c0x);
    ctx.lineTo(w, c0y + slope * (w - c0x));
    ctx.moveTo(0, c0y + slope * c1x);
    ctx.lineTo(w, c0y - slope * (w - c1x));
    ctx.stroke();
    ctx.globalAlpha = base;
    const rules = 3 + Math.floor(t.seed * 4.999);
    const pitch = (c1y - c0y) / (rules + 1);
    ctx.beginPath();
    for (let k = 1; k <= rules; k += 1) {
      const y = snap(c0y + k * pitch);
      const len = 0.35 + 0.6 * hash1(t.seed * 53 + k);
      ctx.moveTo(c0x, y);
      ctx.lineTo(c0x + (c1x - c0x) * len, y);
    }
    ctx.stroke();
  }

  /**
   * Centred mirrored waveform, as tiles.wgsl `audio_surface`: `hair` px strokes
   * laid out by `waveformLayout`, peaks max-pooled per stroke, muted tips 2 hairlines long.
   */
  #audio(t, hair) {
    const peaks = t.peaks !== NONE ? this.peaks[t.peaks / 64] : null;
    if (!peaks) return;
    const ctx = this.ctx;
    const d = this.dpr;
    const { pitch, columns, reach, ...wave } = waveformLayout(t.w, t.h, t.label);
    const x0 = t.x + wave.x;
    const mid = Math.round((t.y + wave.mid) * d) / d;
    const tip = 2 * hair;
    for (let c = 0; c < columns; c += 1) {
      const a = Math.floor((c * 256) / columns);
      const b = Math.min(256, Math.max(a + 1, Math.floor(((c + 1) * 256) / columns)));
      let amp = 0;
      for (let p = a; p < b; p += 1) amp = Math.max(amp, peaks[p] / 255);
      const half = Math.max(amp * reach, 0.5);
      // Device-pixel rows and column, back to tile-local logical px (the context is translated).
      const x = Math.round((x0 + c * pitch) * d) / d - t.x;
      const top = Math.round((mid - half) * d);
      const low = Math.round((mid + half) * d - tip);
      ctx.fillStyle = css.hair3;
      ctx.fillRect(x, top / d - t.y, hair / d, Math.round(2 * half * d) / d);
      ctx.fillStyle = css.muted;
      ctx.fillRect(x, top / d - t.y, hair / d, tip / d);
      ctx.fillRect(x, low / d - t.y, hair / d, tip / d);
    }
  }

  #misc(t) {
    const ctx = this.ctx;
    const base = ctx.globalAlpha; // the entrance fade
    const { w, h } = t;
    ctx.fillStyle = css.hair2;
    ctx.globalAlpha = base * 0.9;
    for (let y = 11; y < h; y += 22) {
      for (let x = 11; x < w; x += 22) {
        ctx.beginPath();
        ctx.arc(x, y, 0.8, 0, 6.2832);
        ctx.fill();
      }
    }
    ctx.globalAlpha = base;
    ctx.strokeStyle = css.hair2;
    ctx.lineWidth = 1 / this.dpr;
    const s = (v) => (Math.floor(v * this.dpr) + 0.5) / this.dpr;
    ctx.strokeRect(s(14), s(14), s(w - 14) - s(14), s(h - 14) - s(14));
  }

  destroy() {
    this.graded.fill(null);
    this.previews.fill(null);
    this.tileCache.clear();
    this.strip = null;
  }
}
