// SPLIT_LOUPE view: the original left of the divider, the Lighter output
// right of it, full colour and unveiled, over the whole stage. Geometry comes from loupe.js; this
// draws it on its own 2D canvas and places the corner labels. app.js opens and closes it.

import { Spring, STRUCTURE, DIRECT } from './motion.js';
import { INSET, hairlinePx } from './layout.js';
import { formatBytes, formatPercent, savingsPercent } from './format.js';
import { COVER, CONTAIN, ZOOM_MAX, NEAREST_ABOVE, INLINE, TWO_LINES, loupeFit, imageRect, divider, dividerSegments, loupeLabelForm, formatScore } from './loupe.js';

const CANVAS = '#141415';
const INK = '#f4f4f5';
/** Radius measured to the centre of the divider ring. */
const RING_R = 5.75;
/** ←/→ move the divider this far (Shift: five times). */
const NUDGE_PX = 10;
/** Wheel delta (px) per e-fold of zoom. */
const ZOOM_RATE = 500;
/** Labels on the contain-fit bars need this much air above them. */
const BAR_CLEARANCE = 8;

function el(tag, className, text) {
  const e = document.createElement(tag);
  e.className = className;
  if (text !== undefined) e.textContent = text;
  return e;
}

export class LoupeView {
  /** `host`: the stage element; `stage`: the Stage (size, safe area, text metrics). */
  constructor({ host, stage }) {
    this.stage = stage;
    this.root = el('div', 'loupe');
    this.root.setAttribute('aria-hidden', 'true');
    this.canvas = el('canvas', 'loupe-canvas');
    this.labels = el('div', 'loupe-labels');
    this.left = el('div', 'lb lb-left');
    this.right = el('div', 'lb lb-right');
    this.labels.append(this.left, this.right);
    this.root.append(this.canvas, this.labels);
    host.insertBefore(this.root, host.querySelector('.chrome'));
    this.ctx = this.canvas.getContext('2d');
    this.state = null;
    this.rect = { x: new Spring(0, STRUCTURE), y: new Spring(0, STRUCTURE), w: new Spring(0, STRUCTURE), h: new Spring(0, STRUCTURE) };
    this.dividerX = new Spring(0, DIRECT);
    this.form = null;
    this.labelKey = '';
    this.boxes = [];
    this.onClosed = null;
  }

  get open() {
    return this.state !== null && !this.state.closing;
  }

  /**
   * Show file `index`: `original` and `output` are decoded images (ImageBitmap or anything
   * drawImage takes, with width/height); `from` the tile rect the view grows out of (null:
   * no tile); `before`/`after` byte sizes; `score` SSIMULACRA2 or null while it is computed.
   */
  show({ index, original, output, from, before, after, score, pointerX, motion }) {
    const W = this.stage.w;
    const H = this.stage.h;
    const image = { w: original.width, h: original.height };
    const slab = { x: 0, y: 0, w: W, h: H };
    this.state = { index, original, output, image, before, after, score, zoom: 1, anchor: { x: W / 2, y: H / 2 }, closing: false, motion };
    const start = from ? imageRect(image, from, COVER, 1, { x: from.x + from.w / 2, y: from.y + from.h / 2 }) : imageRect(image, slab, loupeFit(image, slab), 1, { x: W / 2, y: H / 2 });
    const snap = !motion;
    this.rect.x.to(start.x, true);
    this.rect.y.to(start.y, true);
    this.rect.w.to(start.w, true);
    this.rect.h.to(start.h, true);
    this.#target(snap);
    const x = Number.isFinite(pointerX) ? pointerX : W / 2;
    this.dividerX.to(x, true);
    this.form = null;
    this.labelKey = '';
    this.root.classList.add('on');
    this.stage.invalidate();
  }

  /** The score arrived (server header, or the worker). */
  setScore(index, score) {
    if (!this.state || this.state.index !== index) return;
    this.state.score = score;
    this.labelKey = '';
    this.stage.invalidate();
  }

  close() {
    if (!this.state || this.state.closing) return;
    this.state.closing = true;
    this.root.classList.remove('on');
    const done = () => {
      if (!this.state?.closing) return;
      this.state.original.close?.();
      this.state.output.close?.();
      this.state = null;
      this.ctx.clearRect(0, 0, this.canvas.width, this.canvas.height);
      this.onClosed?.();
    };
    // The 100 ms cross-fade out; the bitmaps go when it is over.
    setTimeout(done, this.stage.motion ? 110 : 0);
  }

  /** Divider follows the pointer (direct spring), clamped to the image when drawn. */
  pointer(x) {
    if (!this.open) return;
    this.dividerX.to(x);
    this.stage.invalidate();
  }

  /** ←/→: move the divider. */
  nudge(dir, big) {
    if (!this.open) return;
    this.dividerX.to(this.dividerX.target + dir * NUDGE_PX * (big ? 5 : 1));
    this.stage.invalidate();
  }

  /** Wheel or pinch: zoom 1-8× about (x, y). */
  zoomBy(deltaY, x, y) {
    if (!this.open) return;
    const s = this.state;
    s.zoom = Math.min(ZOOM_MAX, Math.max(1, s.zoom * Math.exp(-deltaY / ZOOM_RATE)));
    s.anchor = { x, y };
    this.#target(!s.motion);
    this.stage.invalidate();
  }

  setZoom(zoom, x, y) {
    if (!this.open) return;
    const s = this.state;
    s.zoom = Math.min(ZOOM_MAX, Math.max(1, zoom));
    s.anchor = { x, y };
    this.#target(!s.motion);
    this.stage.invalidate();
  }

  get zoom() {
    return this.state?.zoom ?? 1;
  }

  /** The stage resized: the fit and the rect follow. */
  resize() {
    if (!this.state) return;
    this.#target(true);
    this.labelKey = '';
  }

  #slab() {
    return { x: 0, y: 0, w: this.stage.w, h: this.stage.h };
  }

  #target(snap) {
    const s = this.state;
    const slab = this.#slab();
    s.fit = loupeFit(s.image, slab);
    const r = imageRect(s.image, slab, s.fit, s.zoom, s.anchor);
    // The 1× rect, so a frame knows how far it is zoomed (nearest-neighbour above 2×).
    s.base = imageRect(s.image, slab, s.fit, 1, s.anchor);
    s.target = r;
    this.rect.x.to(r.x, snap);
    this.rect.y.to(r.y, snap);
    this.rect.w.to(r.w, snap);
    this.rect.h.to(r.h, snap);
  }

  /** One frame (the stage's animator): springs, the canvas and the labels. True while moving. */
  step(dt) {
    const s = this.state;
    if (!s) return false;
    let busy = false;
    for (const sp of [this.rect.x, this.rect.y, this.rect.w, this.rect.h, this.dividerX]) if (sp.step(dt)) busy = true;
    this.#draw();
    return busy;
  }

  #draw() {
    const s = this.state;
    const stage = this.stage;
    const W = stage.w;
    const H = stage.h;
    const dpr = stage.dpr;
    const pw = Math.max(1, Math.round(W * dpr));
    const ph = Math.max(1, Math.round(H * dpr));
    if (this.canvas.width !== pw || this.canvas.height !== ph) {
      this.canvas.width = pw;
      this.canvas.height = ph;
    }
    const ctx = this.ctx;
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.fillStyle = CANVAS;
    ctx.fillRect(0, 0, W, H);
    const r = { x: this.rect.x.value, y: this.rect.y.value, w: this.rect.w.value, h: this.rect.h.value };
    const slab = this.#slab();
    const d = divider(r, slab, this.dividerX.value);
    // Nearest-neighbour above 2× so artefacts read as pixels.
    const zoomNow = s.base ? r.w / Math.max(1, s.base.w) : 1;
    ctx.imageSmoothingEnabled = zoomNow <= NEAREST_ABOVE;
    ctx.imageSmoothingQuality = 'high';
    ctx.save();
    ctx.beginPath();
    ctx.rect(0, 0, d.x, H);
    ctx.clip();
    ctx.drawImage(s.original, r.x, r.y, r.w, r.h);
    ctx.restore();
    ctx.save();
    ctx.beginPath();
    ctx.rect(d.x, 0, W - d.x, H);
    ctx.clip();
    ctx.drawImage(s.output, r.x, r.y, r.w, r.h);
    ctx.restore();

    this.#placeLabels(s, W, H);

    // The 1 px divider on whole device pixels, broken for the node and the labels it crosses.
    const hair = hairlinePx(dpr) / dpr;
    const x = Math.round(d.x * dpr) / dpr - hair / 2;
    ctx.fillStyle = INK;
    for (const [y0, y1] of dividerSegments(d, true, this.boxes)) ctx.fillRect(x, y0, hair, y1 - y0);
    ctx.strokeStyle = INK;
    ctx.lineWidth = 1;
    ctx.beginPath();
    ctx.arc(d.x, d.nodeY, RING_R, 0, Math.PI * 2);
    ctx.stroke();
  }

  /** Corner labels: the first form that fits, the right block right-aligned to W − 20. */
  #placeLabels(s, W, H) {
    const stage = this.stage;
    const lm = stage.labelMetrics();
    const font = lm.meta.font;
    const m = (text) => stage.measure.width(text, font);
    const before = formatBytes(s.before);
    const after = s.after >= 0 ? formatBytes(s.after) : '···';
    const pct = s.after >= 0 ? formatPercent(savingsPercent(s.before, s.after)) : '';
    const score = formatScore(s.score);
    const { left: sl, right: sr, bottom: lift } = stage.safe;
    const width = W - sl - sr;
    const rightTail = [after, pct, score].filter(Boolean);
    const widths = {
      left: m(`ORIGINAL ${before}`),
      right: m(`LIGHTER ${rightTail.join('  ')}`),
      leftLine: Math.max(m('ORIGINAL'), m(before)),
      rightLine: Math.max(m('LIGHTER'), m(rightTail.join('  '))),
    };
    const form = loupeLabelForm(width, widths, this.form);
    this.form = form;
    const bare = s.fit === CONTAIN && this.#barFits(s, H, lm, form);
    const key = `${form}|${before}|${after}|${pct}|${score}|${W}|${H}|${sl}|${sr}|${lift}|${bare}|${lm.key}`;
    if (key === this.labelKey) return;
    this.labelKey = key;
    const span = (cls, text) => el('span', cls, text);
    const line = (...parts) => {
      const div = el('div', 'll');
      for (const p of parts) if (p) div.append(p);
      return div;
    };
    const gap = () => document.createTextNode('  ');
    const space = () => document.createTextNode(' ');
    this.left.textContent = '';
    this.right.textContent = '';
    if (form === INLINE) {
      this.left.append(line(span('k', 'ORIGINAL'), space(), span('v', before)));
      this.right.append(line(span('k', 'LIGHTER'), space(), span('v', after), pct ? gap() : null, pct ? span('s', pct) : null, gap(), span('k', score)));
    } else {
      this.left.append(line(span('k', 'ORIGINAL')), line(span('v', before)));
      if (form === TWO_LINES) {
        this.right.append(line(span('k', 'LIGHTER')), line(span('v', after), pct ? gap() : null, pct ? span('s', pct) : null, gap(), span('k', score)));
      } else {
        this.right.append(line(span('k', 'LIGHTER')), line(span('v', after), pct ? gap() : null, pct ? span('s', pct) : null), line(span('k', score)));
      }
    }
    this.labels.classList.toggle('bare', bare);
    this.labels.style.font = font;
    this.labels.style.lineHeight = `${lm.meta.lb}px`;
    this.labels.style.setProperty('--lb-gap', `${lm.second - lm.meta.lb}px`);
    const bottom = lm.metaBottom + lift;
    this.left.style.left = `${INSET + sl}px`;
    this.left.style.bottom = `${bottom}px`;
    this.right.style.right = `${INSET + sr}px`;
    this.right.style.bottom = `${bottom}px`;
    // Line boxes the divider breaks around (stage coordinates), read once per change.
    const host = this.root.getBoundingClientRect();
    this.boxes = [...this.labels.querySelectorAll('.ll')].map((n) => {
      const b = n.getBoundingClientRect();
      return { x: b.left - host.left, y: b.top - host.top, w: b.width, h: b.height };
    });
  }

  /** In contain-fit the labels sit on the bar under the image when they fit there (no halo). */
  #barFits(s, H, lm, form) {
    if (!s.target) return false;
    const lines = form === INLINE ? 1 : form === TWO_LINES ? 2 : 3;
    const block = lm.B + lm.meta.cap + (lines - 1) * lm.second;
    return s.target.y + s.target.h + BAR_CLEARANCE <= H - this.stage.safe.bottom - block;
  }
}
