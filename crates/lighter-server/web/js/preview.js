// Tile previews: monochrome luma, the subject centroid, the adaptive veil, waveform peaks and
// page aspects. Server previews come from the codec's own decode; the browser
// decodes a local file itself when the server has none (see README.md "Previews").

import { LANDSCAPE, nextOrientation, solveGrid } from './layout.js';
import { extensionOf } from './schema.js';

/** Default decode edge when no session edge is known. */
export const PREVIEW_EDGE = 256;
export const PEAK_BUCKETS = 256;
// The preview long edge comes from N and the monitor, on this ladder, with
// Σ N·e² ≤ 8 Mi px per session.
const PREVIEW_LADDER = [128, 192, 256, 384, 512, 768, 1024, 1536, 2048];
const PREVIEW_BUDGET_PX = 8 * 1024 * 1024;
const PREVIEW_TILE_LIMIT = 100;
const LABEL_LUMA_MAX = 0.45;
const VEIL_MIN = 0.38;
const VEIL_MAX = 0.62;

/**
 * Longest tile edge when `n` tiles fill `w` × `h` with the solver (first layout, no
 * memory): N = 1 the whole area, N = 2 halves along the long axis, otherwise balanced rows.
 */
export function longestTileEdge(n, w, h) {
  const W = Math.max(1, w);
  const H = Math.max(1, h);
  if (n <= 1) return Math.max(W, H);
  const orientation = nextOrientation(null, W, H);
  if (n === 2) return orientation === LANDSCAPE ? Math.max(W / 2, H) : Math.max(W, H / 2);
  // A work area too small for any tile falls back to its short side (never happens on a real monitor).
  const grid = solveGrid(n, W, H, orientation);
  return grid ? Math.max(H / grid.rows, W / (grid.short > 0 ? grid.k - 1 : grid.k)) : Math.min(W, H);
}

/**
 * Preview long edge for a session of `count` files on a monitor of `screen` = [w, h] device
 * px: enough for a cover crop of the largest tile without upsampling, inside
 * the per-session budget; 0 above 100 files.
 */
export function previewEdgeFor(count, screen = [1920, 1080]) {
  if (count < 1 || count > PREVIEW_TILE_LIMIT) return 0;
  const need = 1.5 * longestTileEdge(count, screen[0], screen[1]);
  const budget = Math.min(2048, Math.sqrt(PREVIEW_BUDGET_PX / count));
  const ceil = PREVIEW_LADDER.find((e) => e >= need) ?? PREVIEW_LADDER.at(-1);
  const floor = PREVIEW_LADDER.findLast((e) => e <= budget) ?? PREVIEW_LADDER[0];
  return Math.min(ceil, floor);
}

/** Preview sizes depend on the monitor dimensions in device pixels. */
export function screenPixels() {
  const dpr = globalThis.devicePixelRatio || 1;
  const s = globalThis.screen;
  return s?.width > 0 ? [Math.round(s.width * dpr), Math.round(s.height * dpr)] : [1920, 1080];
}

/**
 * Area-average a luma preview so its long edge is at most `edge`; returns the preview itself
 * when it already fits. The centroid is normalized, so it carries over unchanged.
 */
export function fitLuma(preview, edge) {
  const { luma, width, height } = preview;
  const scale = edge / Math.max(width, height);
  if (scale >= 1) return preview;
  const w = Math.max(1, Math.round(width * scale));
  const h = Math.max(1, Math.round(height * scale));
  const out = new Uint8Array(w * h);
  const xs = new Uint32Array(w + 1);
  for (let x = 0; x <= w; x += 1) xs[x] = Math.min(width, Math.round((x * width) / w));
  for (let y = 0; y < h; y += 1) {
    const y0 = Math.round((y * height) / h);
    const y1 = Math.max(y0 + 1, Math.round(((y + 1) * height) / h));
    for (let x = 0; x < w; x += 1) {
      const x0 = xs[x];
      const x1 = Math.max(x0 + 1, xs[x + 1]);
      let sum = 0;
      for (let sy = y0; sy < y1; sy += 1) {
        const row = sy * width;
        for (let sx = x0; sx < x1; sx += 1) sum += luma[row + sx];
      }
      out[y * w + x] = Math.round(sum / ((y1 - y0) * (x1 - x0)));
    }
  }
  return { ...preview, luma: out, width: w, height: h };
}

/** Rec. 709 luma of RGBA8 (alpha over black), plus a luma²-weighted centroid in 0..1. */
export function lumaFromRgba(pixels, width, height) {
  const luma = new Uint8Array(width * height);
  let sx = 0;
  let sy = 0;
  let sw = 0;
  for (let y = 0, i = 0; y < height; y += 1) {
    for (let x = 0; x < width; x += 1, i += 1) {
      const o = i * 4;
      const a = pixels[o + 3] / 255;
      const l = (0.2126 * pixels[o] + 0.7152 * pixels[o + 1] + 0.0722 * pixels[o + 2]) * a;
      luma[i] = l;
      const w = (l / 255) ** 2;
      sx += (x + 0.5) * w;
      sy += (y + 0.5) * w;
      sw += w;
    }
  }
  const centroid = sw > 1e-6 ? [sx / sw / width, sy / sw / height] : [0.5, 0.5];
  return { luma, width, height, centroid };
}

/**
 * Cover-fit crop of a preview for a tile of aspect `tileAspect` (w/h), centred on the luma
 * centroid so subjects stay inside narrow slices. Returns normalized [u0, v0, us, vs].
 */
export function coverCrop(preview, tileAspect) {
  const aspect = preview.width / preview.height;
  const [cu, cv] = preview.centroid;
  if (aspect > tileAspect) {
    const us = tileAspect / aspect;
    const u0 = Math.min(1 - us, Math.max(0, cu - us / 2));
    return [u0, 0, us, 1];
  }
  const vs = aspect / tileAspect;
  const v0 = Math.min(1 - vs, Math.max(0, cv - vs / 2));
  return [0, v0, 1, vs];
}

/**
 * Veil multiplier (1 − veil alpha, 0.38-0.62) so the 95th-percentile luma under the label band
 * — the bottom `bandFraction` of the tile — stays at or below 0.45.
 */
export function veilFor(preview, crop, bandFraction) {
  const { luma, width, height } = preview;
  const [u0, v0, us, vs] = crop;
  const x0 = Math.max(0, Math.floor(u0 * width));
  const x1 = Math.min(width, Math.ceil((u0 + us) * width));
  const y1 = Math.min(height, Math.ceil((v0 + vs) * height));
  const y0 = Math.max(0, Math.min(y1 - 1, Math.floor((v0 + vs * (1 - bandFraction)) * height)));
  const hist = new Uint32Array(256);
  let n = 0;
  for (let y = y0; y < y1; y += 1) {
    for (let x = x0; x < x1; x += 1) {
      hist[luma[y * width + x]] += 1;
      n += 1;
    }
  }
  if (n === 0) return VEIL_MAX;
  const target = Math.ceil(n * 0.95);
  let acc = 0;
  let p95 = 255;
  for (let v = 0; v < 256; v += 1) {
    acc += hist[v];
    if (acc >= target) {
      p95 = v;
      break;
    }
  }
  const p = p95 / 255;
  if (p <= 0) return VEIL_MAX;
  return Math.min(VEIL_MAX, Math.max(VEIL_MIN, LABEL_LUMA_MAX / p));
}

/** The shader's mild S-curve, for the Canvas 2D path. */
export function sCurve(v) {
  return v + (v * v * (3 - 2 * v) - v) * 0.25;
}

/** Peak envelope of decoded audio: `buckets` values 0..255, normalized to the loudest. */
export function peaksFromChannels(channels, buckets = PEAK_BUCKETS) {
  const peaks = new Uint8Array(buckets);
  const length = channels[0]?.length || 0;
  if (length === 0) return peaks;
  const raw = new Float32Array(buckets);
  let max = 0;
  for (let b = 0; b < buckets; b += 1) {
    const s0 = Math.floor((b * length) / buckets);
    const s1 = Math.max(s0 + 1, Math.floor(((b + 1) * length) / buckets));
    let m = 0;
    for (const ch of channels) {
      for (let s = s0; s < s1; s += 1) {
        const v = Math.abs(ch[s]);
        if (v > m) m = v;
      }
    }
    raw[b] = m;
    if (m > max) max = m;
  }
  if (max > 0) for (let b = 0; b < buckets; b += 1) peaks[b] = Math.round((raw[b] / max) * 255);
  return peaks;
}

/** Default page aspect (w/h) by format when the server did not report the real page size. */
export function defaultPageAspect(name) {
  switch (extensionOf(name)) {
    case 'pptx':
    case 'odp':
    case 'key':
      return 16 / 9;
    case 'xlsx':
    case 'ods':
      return 297 / 210;
    case 'pdf':
      return 210 / 297;
    case 'epub':
      return 2 / 3;
    default:
      return 8.5 / 11; // OOXML default page: US Letter
  }
}

function canvas2d(width, height) {
  if (typeof OffscreenCanvas !== 'undefined') {
    const c = new OffscreenCanvas(width, height);
    return c.getContext('2d', { willReadFrequently: true });
  }
  const c = document.createElement('canvas');
  c.width = width;
  c.height = height;
  return c.getContext('2d', { willReadFrequently: true });
}

/** Draw any image source into a long edge of at most `edge` px and return its luma preview. */
export function previewFromSource(source, srcWidth, srcHeight, edge = PREVIEW_EDGE) {
  const scale = Math.min(1, edge / Math.max(srcWidth, srcHeight));
  const width = Math.max(1, Math.round(srcWidth * scale));
  const height = Math.max(1, Math.round(srcHeight * scale));
  const ctx = canvas2d(width, height);
  ctx.imageSmoothingQuality = 'high';
  ctx.drawImage(source, 0, 0, width, height);
  const { data } = ctx.getImageData(0, 0, width, height);
  return lumaFromRgba(data, width, height);
}

/**
 * Decode an image blob in the browser at preview size. The decoder scales while it decodes
 * (off the main thread) to twice the edge, and the canvas then filters down to the edge.
 */
export async function decodeImage(blob, edge = PREVIEW_EDGE) {
  const bitmap = await createImageBitmap(blob, { resizeWidth: Math.min(4096, edge * 2), resizeQuality: 'high' });
  try {
    return previewFromSource(bitmap, bitmap.width, bitmap.height, edge);
  } finally {
    bitmap.close();
  }
}

/** One frame at 10 % of the video (at most 1 s in), or null when the browser cannot play it. */
export function decodeVideo(blob, edge = PREVIEW_EDGE, timeoutMs = 4000) {
  return new Promise((resolve) => {
    const url = URL.createObjectURL(blob);
    const video = document.createElement('video');
    let settled = false;
    const finish = (value) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      video.removeAttribute('src');
      video.load();
      URL.revokeObjectURL(url);
      resolve(value);
    };
    const timer = setTimeout(() => finish(null), timeoutMs);
    video.muted = true;
    video.preload = 'auto';
    video.onerror = () => finish(null);
    video.onloadedmetadata = () => {
      video.currentTime = Math.min(1, (video.duration || 0) * 0.1);
    };
    video.onseeked = () => {
      try {
        finish(previewFromSource(video, video.videoWidth, video.videoHeight, edge));
      } catch {
        finish(null);
      }
    };
    video.src = url;
  });
}

/** Waveform peaks from an audio file the browser can decode; skipped above `maxBytes`. */
export async function decodeAudio(blob, maxBytes = 64e6) {
  if (blob.size > maxBytes || typeof OfflineAudioContext === 'undefined') return null;
  const ctx = new OfflineAudioContext(1, 1, 44100);
  try {
    const buffer = await ctx.decodeAudioData(await blob.arrayBuffer());
    const channels = [];
    for (let c = 0; c < buffer.numberOfChannels; c += 1) channels.push(buffer.getChannelData(c));
    return peaksFromChannels(channels);
  } catch {
    return null;
  }
}

/** Long edge a vector image without an intrinsic size is drawn at in the loupe. */
const VECTOR_EDGE = 2048;

/**
 * The loupe uses the full image or the video frame shown in the preview.
 * Return a colour bitmap at the original resolution, or null when the browser
 * cannot decode it.
 */
export async function decodeFull(blob, video = false) {
  if (video) return videoFrame(blob);
  try {
    return await createImageBitmap(blob);
  } catch {
    // SVG (and anything else only <img> reads) goes through an element.
  }
  const url = URL.createObjectURL(blob);
  try {
    const img = new Image();
    img.decoding = 'async';
    img.src = url;
    await img.decode();
    let w = img.naturalWidth;
    let h = img.naturalHeight;
    if (!(w > 0 && h > 0)) {
      w = VECTOR_EDGE;
      h = VECTOR_EDGE;
    } else if (/svg/i.test(blob.type) && Math.max(w, h) < VECTOR_EDGE) {
      const k = VECTOR_EDGE / Math.max(w, h);
      w = Math.round(w * k);
      h = Math.round(h * k);
    }
    return await createImageBitmap(img, { resizeWidth: w, resizeHeight: h, resizeQuality: 'high' });
  } catch {
    return null;
  } finally {
    URL.revokeObjectURL(url);
  }
}

/** The frame decodeVideo previews (10 % in, at most 1 s), as a full-size ImageBitmap. */
function videoFrame(blob, timeoutMs = 6000) {
  return new Promise((resolve) => {
    const url = URL.createObjectURL(blob);
    const video = document.createElement('video');
    let settled = false;
    const finish = (value) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      video.removeAttribute('src');
      video.load();
      URL.revokeObjectURL(url);
      resolve(value);
    };
    const timer = setTimeout(() => finish(null), timeoutMs);
    video.muted = true;
    video.preload = 'auto';
    video.onerror = () => finish(null);
    video.onloadedmetadata = () => {
      video.currentTime = Math.min(1, (video.duration || 0) * 0.1);
    };
    video.onseeked = () => {
      createImageBitmap(video).then(finish, () => finish(null));
    };
    video.src = url;
  });
}
