// SPLIT_LOUPE geometry, ported from lighter-ui's layout/loupe.rs: the fit,
// the zoomed image rect, the divider and its breaks, and the label forms. No DOM.

import { INSET, LABEL_SPARE } from './layout.js';

/** Cover is kept only while it shows at least half of the image. */
export const COVER_MIN_KEPT = 0.5;
export const ZOOM_MAX = 8;
/** Gap between the left and right label blocks, inline and stacked. */
export const INLINE_GAP = 45;
export const STACKED_GAP = 30;
/** The divider breaks this far above and below a label line box it crosses. */
export const LABEL_CLEARANCE = 3;
/** The 12 px node: the divider stops at its ring. */
export const NODE_RADIUS = 6;
/** Above 2× the zoomed image is sampled nearest-neighbour, so artefacts stay pixels. */
export const NEAREST_ABOVE = 2;

export const COVER = 'cover';
export const CONTAIN = 'contain';

export const INLINE = 0;
export const TWO_LINES = 1;
export const THREE_LINES = 2;

/** Share of the image's area that cover-fit keeps on screen. */
export function coverKept(image, slab) {
  const ai = Math.max(1, image.w) / Math.max(1, image.h);
  const as = Math.max(1, slab.w) / Math.max(1, slab.h);
  return Math.min(ai, as) / Math.max(ai, as);
}

export function loupeFit(image, slab) {
  return coverKept(image, slab) < COVER_MIN_KEPT ? CONTAIN : COVER;
}

/**
 * The image's rect in the slab for `fit` at `zoom` (1-8) about `anchor`: centred, and while it
 * is larger than the slab it never shows the canvas past its edges.
 */
export function imageRect(image, slab, fit, zoom, anchor) {
  const iw = Math.max(1, image.w);
  const ih = Math.max(1, image.h);
  const sw = Math.max(1, slab.w);
  const sh = Math.max(1, slab.h);
  const base = fit === CONTAIN ? Math.min(sw / iw, sh / ih) : Math.max(sw / iw, sh / ih);
  const z = Math.min(ZOOM_MAX, Math.max(1, zoom));
  const w = iw * base;
  const h = ih * base;
  const x0 = slab.x + (sw - w) / 2;
  const y0 = slab.y + (sh - h) / 2;
  const zw = w * z;
  const zh = h * z;
  const axis = (pos, len, start, extent) => (len >= extent ? Math.max(start + extent - len, Math.min(start, pos)) : start + (extent - len) / 2);
  return {
    x: axis(anchor.x - (anchor.x - x0) * z, zw, slab.x, sw),
    y: axis(anchor.y - (anchor.y - y0) * z, zh, slab.y, sh),
    w: zw,
    h: zh,
  };
}

function intersection(a, b) {
  const x = Math.max(a.x, b.x);
  const y = Math.max(a.y, b.y);
  const r = Math.min(a.x + a.w, b.x + b.w);
  const bottom = Math.min(a.y + a.h, b.y + b.h);
  return { x, y, w: Math.max(0, r - x), h: Math.max(0, bottom - y) };
}

/**
 * The divider at `pointerX`: clamped to the image's visible x range and spanning its visible
 * height (the whole slab in cover, only the image in contain-fit); the node sits mid-span.
 */
export function divider(image, slab, pointerX) {
  const v = intersection(image, slab);
  const x = Math.min(Math.max(v.x, v.x + v.w), Math.max(v.x, pointerX));
  const top = v.y;
  const bottom = v.y + v.h;
  return { x, top, bottom, nodeY: (top + bottom) / 2 };
}

/**
 * Drawn pieces `[y0, y1]` of the divider: it breaks for the node's ring and for up to two label
 * line boxes it crosses (each grown by LABEL_CLEARANCE), so it never strikes through numbers.
 */
export function dividerSegments(d, node, boxes) {
  const gaps = boxes
    .filter((b) => d.x >= b.x && d.x <= b.x + b.w)
    .slice(0, 2)
    .map((b) => [b.y - LABEL_CLEARANCE, b.y + b.h + LABEL_CLEARANCE]);
  if (node) gaps.push([d.nodeY - NODE_RADIUS, d.nodeY + NODE_RADIUS]);
  gaps.sort((a, b) => a[0] - b[0]);
  const out = [];
  let y = d.top;
  for (const [g0, g1] of gaps) {
    if (g0 > y) out.push([y, Math.min(g0, d.bottom)]);
    y = Math.max(y, g1);
    if (y >= d.bottom) break;
  }
  if (y < d.bottom) out.push([y, d.bottom]);
  return out.filter(([a, b]) => b > a);
}

/**
 * First label layout that fits. Try one line, then two per side, then the right
 * block in three lines. `m` = { left, right, leftLine, rightLine } ink widths; a roomier form
 * than `current` returns only with LABEL_SPARE px to spare.
 */
export function loupeLabelForm(w, m, current = null) {
  const spare = (f) => (current !== null && current !== undefined && f < current ? LABEL_SPARE : 0);
  if (2 * INSET + m.left + INLINE_GAP + m.right <= w - spare(INLINE)) return INLINE;
  if (2 * INSET + m.leftLine + STACKED_GAP + m.rightLine <= w - spare(TWO_LINES)) return TWO_LINES;
  return THREE_LINES;
}

/** Show the rounded SSIMULACRA2 score or a placeholder while it loads. */
export function formatScore(score) {
  if (score === null || score === undefined || !Number.isFinite(score)) return 'SSIM ···';
  return `SSIM ${Math.round(Math.max(0, Math.min(100, score)))}`;
}
