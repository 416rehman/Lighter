// The slab's canvas stage: IDLE dot field, tiles (N ≤ 100) and the micro-mosaic, their labels,
// hover, gestures and selection. Geometry comes from layout.js. The loop is
// event-driven: a frame is produced only while something moves, and a static slab renders
// nothing.

import { Spring, Tween, STRUCTURE, DIRECT, FADE_IN, REDUCED_FADE, COUNT_UP_MS, staggerDelay, easeOutQuint, clamp01 } from './motion.js';
import {
  tierFor,
  layoutMemory,
  resolveLayout,
  tileRects,
  hitTile,
  neighbor,
  bandLayout,
  hitBand,
  mosaicGrid,
  hitSquare,
  squareRect,
  fieldRadii,
  fieldPitchPx,
  titlePx,
  titleBaselines,
  halftonePitch,
  textSize,
  lineBox,
  hairlinePx,
  fullLabelFormClear,
  percentLabelsFit,
  bandLabelFormClear,
  slotForm,
  smallestTile,
  labelBaseline,
  secondLine,
  labelBlockHeights,
  intersects,
  IDLE,
  SINGLE,
  DUAL,
  ROW,
  GRID,
  MOSAIC,
  LANDSCAPE,
  COL_MAJOR,
  ROW_MAJOR,
  OTHER,
  TILE_LIMIT,
  INSET,
  FULL_FORMS,
  BAND_FORMS,
} from './layout.js';
import { stateOf, valueOf, hashOf, decayOf, groupOf, ACTIVE, FINAL, ERROR_VALUE, DECAY_MAX } from './cells.js';
import { TileRecords, BandRecords, kindForGroup, showActivity, KIND_VISUAL, KIND_DOC, KIND_AUDIO, T_QUEUED, T_ACTIVE, T_DONE, T_OPTIMAL, T_ERROR, NONE } from './scene.js';
import { coverCrop, veilFor, defaultPageAspect, previewEdgeFor, fitLuma, screenPixels } from './preview.js';
import { formatBytes, formatChange, formatPercent, savingsPercent, formatCount, truncateMiddleChars, ARROW } from './format.js';
import { Roll, Measure, bodyFont, metaFont, titleFont } from './labels.js';
import { buildKnockout } from './knockout.js';

const COLLAPSE_MS = 120;
const LENS_RELAX_MS = 400;
const HOVER_RETURN_MS = 400;
const INTRO_MS = 160;
const DIM = 0.35;
const DIM_MS = 180;
const RECEDE = 0.9; // Dim the dots when settings are open.
const LABEL_BAND = 60; // px under the label that the adaptive veil keeps dark
const MOSAIC_ORDER_MS = 250; // regroup at most 4× a second while files are sniffed
const MISC_TINT = [0.14, 0.14, 0.15];
const LONG_PRESS_MS = 400;
const SLOP = { mouse: 4, pen: 6, touch: 10 };
const TAP_MS = 1000; // a click must follow its pointerup within this
const LABEL_SHIFT_PX = 120; // a finger this close to the hover label's baseline moves it right
// Labels meeting the slot's box, grown 8 above and below and two meta two-space gaps (34 at
// t = 1) to each side, yield to it, so a tile's percent on the slot's baseline never reads as
// part of the hovered file's line.
const SLOT_CLEAR = 8;
const LIT = 1.25; // Brightness for a matching file.
const PCT_CLEAR = 6; // Space between a percentage and the tile edge.
const FIELD_ALPHA = 0.16;
const DRAG_ALPHA_GAIN = 2.2;
const DRAG_RADII = 0.93;
const GATHER = 0.95;
/** A running file's percentage is fitted as its widest value, so the form holds while it counts. */
const PROGRESS_REFERENCE = '100%';

function tileState(v) {
  const st = stateOf(v);
  if (st < FINAL) return st; // T_QUEUED, T_ACTIVE, T_DONE share the cell values
  return valueOf(v) === ERROR_VALUE ? T_ERROR : T_OPTIMAL;
}

class TileAnim {
  constructor(rect, born) {
    this.x = new Spring(rect.x, STRUCTURE);
    this.y = new Spring(rect.y, STRUCTURE);
    this.w = new Spring(rect.w, STRUCTURE);
    this.h = new Spring(rect.h, STRUCTURE);
    this.born = born;
    this.front = new Tween(0);
    this.frontTarget = 0;
    this.state = -1;
    this.countStart = -Infinity;
    this.dim = new Tween(1);
    this.cropKey = '';
    this.crop = [0, 0, 1, 1];
    this.veil = 0.5;
    this.label = null;
    this.form = null; // Full labels apply to one or two tiles.
  }
}

export class Stage {
  constructor({ el, canvas, labels, session, onLayout }) {
    this.el = el;
    this.canvas = canvas;
    this.labelsEl = labels;
    this.session = session;
    this.onLayout = onLayout || (() => {});
    this.renderer = null;
    this.schema = null;
    this.reduced = matchMedia('(prefers-reduced-motion: reduce)');
    this.reduced.addEventListener('change', () => this.invalidate());
    this.w = 0;
    this.h = 0;
    this.dpr = 1;
    this.t = 1; // Text scale relative to a 16 px root font.
    this.measure = new Measure();
    this.memory = layoutMemory();
    this.arr = { tier: IDLE, orientation: LANDSCAPE };
    this.arrKey = '';

    this.contract = new Spring(0, STRUCTURE);
    this.collapse = new Tween(0);
    this.fieldOpacity = new Tween(1);
    this.recede = new Tween(1);
    // DRAG_OVER over a session: the files dim to 0.35 under the Release block.
    this.dragDim = new Tween(1);
    this.lens = new Tween(0);
    this.px = new Spring(0, DIRECT);
    this.py = new Spring(0, DIRECT);
    this.lensInside = false;
    this.shownAt = performance.now();
    this.fieldTime = 0;
    this.knockout = null;
    this.knockKey = '';
    this.titleK = 1;

    this.tier = IDLE;
    this.tiles = [];
    this.rects = [];
    this.layoutKey = '';
    this.previews = new Map();
    this.records = new TileRecords();
    this.bandRecords = new BandRecords();
    this.bands = [];
    this.bandDims = new Map();
    this.bandLabels = new Map();
    this.bandForms = new Map();
    this.order = null; // fill order of the mosaic (the session's, or remapped / identity)
    this.inverse = null;
    this.identity = new Uint32Array(0);
    this.orderAt = 0;
    this.sentOrder = null; // the order array last uploaded to the renderer
    this.mosaicKey = '';
    this.dropAt = -Infinity;
    this.percentShown = null; // Decide once per layout whether percentages fit.

    this.selection = null;
    this.focused = false;
    this.hoverIndex = -1;
    this.pointerAt = NaN; // last mouse/pen x over the stage, where the loupe's divider starts
    this.hoverShown = -1;
    this.hoverUntil = 0;
    this.pips = new Set(); // files with explicit overrides (3 px pip)
    this.fontsReady = false;
    this.names = null; // async name lookup for mosaic hover: (index) => Promise<string>

    // Chrome zones no label ink may enter, slab-local logical px; app.js keeps them current.
    this.zones = [];
    // Page mode: how far the safe area pushes labels in beyond the 20 px inset.
    this.safe = { top: 0, left: 0, right: 0, bottom: 0 };
    this.page = false; // In Page mode the stage fills the screen.
    // Called after the stage changes size, so app.js can move the chrome zones with it.
    this.onResize = null;
    // Gestures: the press in progress, a recognised tap waiting for its click, scrubbing.
    this.press = null;
    this.tap = null;
    this.scrub = null;
    // Filter: files of a matched type light up, 1.25× with a 1 px frontier rim.
    this.highlight = null; // { groups: Set<group index>, files: Set<file index> }
    // A transient message takes the bottom-left slot; the live region reads it.
    this.message = null; // { text, until }
    this.msgTimer = 0;
    this.msgYield = false;
    // SPLIT_LOUPE: pointer moves steer its divider while it is open; a touch long press
    // on a visual file opens it (`onLongPress` answers true) and lifting the finger closes it.
    this.loupe = null;
    this.onLongPress = null;
    this.onPressEnd = null;
    this.pinch = null;

    this.animators = new Set();
    this.raf = 0;
    this.last = 0;
    this.frameTimes = [];
    this.frames = 0;
    this.frame = this.frame.bind(this);

    this.hoverFrame = document.createElement('div');
    this.hoverFrame.className = 'hover-frame';
    this.hoverFrame.hidden = true;
    this.selFrame = document.createElement('div');
    this.selFrame.className = 'sel-frame';
    this.underline = document.createElement('div');
    this.underline.className = 'band-underline';
    this.msgEl = document.createElement('div');
    this.msgEl.className = 'msg';
    this.msgEl.setAttribute('aria-hidden', 'true');
    this.hlFrames = [];
    labels.parentElement.append(this.hoverFrame, this.selFrame, this.underline, this.msgEl);

    // The exact device-pixel box keeps hairlines crisp at DPR 1.25, 2.625…
    const observer = new ResizeObserver(([entry]) => {
      const box = entry?.devicePixelContentBoxSize?.[0];
      this.resize(box ? [box.inlineSize, box.blockSize] : null);
    });
    try {
      observer.observe(el, { box: 'device-pixel-content-box' });
    } catch {
      observer.observe(el);
    }
    this.#watchPixelRatio();
    this.resize();
  }

  /** A monitor or zoom change alters devicePixelRatio without resizing the element. */
  #watchPixelRatio() {
    const query = matchMedia(`(resolution: ${window.devicePixelRatio || 1}dppx)`);
    query.addEventListener(
      'change',
      () => {
        this.resize();
        this.#watchPixelRatio();
      },
      { once: true },
    );
  }

  get motion() {
    return !this.reduced.matches;
  }

  setRenderer(renderer) {
    this.renderer = renderer;
    renderer.repaint = () => this.invalidate();
    this.resize(); // a fresh canvas starts at 300 × 150
    renderer.resize(this.w, this.h, this.dpr);
    this.#syncPreviewEdge();
    for (const t of this.tiles) t.cropKey = '';
    this.session.allDirty = true;
    this.sentOrder = null;
    this.mosaicKey = '';
    this.invalidate();
  }

  setSchema(schema) {
    this.schema = schema;
    this.mosaicKey = '';
    this.invalidate();
  }

  /** `px`: the stage's size in device pixels when the browser reports it exactly. */
  resize(px = null) {
    const r = this.el.getBoundingClientRect();
    const dpr = window.devicePixelRatio || 1;
    const t = Math.min(3, Math.max(1, (parseFloat(getComputedStyle(document.documentElement).fontSize) || 16) / 16));
    const same = r.width === this.w && r.height === this.h && dpr === this.dpr && t === this.t;
    // Keep the last exact box until the size or scale moves; the observer then reports anew.
    // A box that disagrees with the CSS size × scale by more than rounding (device emulation
    // reports one at scale 1) is ignored.
    if (px && Math.abs(px[0] - r.width * dpr) <= 1 && Math.abs(px[1] - r.height * dpr) <= 1) this.devicePx = px;
    else if (!same) this.devicePx = null;
    const pw = Math.max(1, this.devicePx ? this.devicePx[0] : Math.round(r.width * dpr));
    const ph = Math.max(1, this.devicePx ? this.devicePx[1] : Math.round(r.height * dpr));
    if (same && pw === this.canvas.width && ph === this.canvas.height) return;
    if (t !== this.t) this.measure.clear();
    this.w = r.width;
    this.h = r.height;
    this.dpr = dpr;
    this.t = t;
    this.canvas.width = pw;
    this.canvas.height = ph;
    this.renderer?.resize(this.w, this.h, dpr);
    this.layoutKey = '';
    this.mosaicKey = '';
    this.arrKey = '';
    this.layoutTitle();
    this.onResize?.();
    this.invalidate();
  }

  get pw() {
    return this.canvas.width;
  }

  get ph() {
    return this.canvas.height;
  }

  /** Fonts arrived: every measured width and the knockout change. */
  fontsLoaded() {
    this.measure.clear();
    this.fontsReady = true;
    this.knockKey = '';
    this.layoutTitle();
    for (const t of this.tiles) {
      if (t.label) t.label.key = '';
    }
    this.invalidate();
  }

  /**
   * The IDLE title block: title size from the window with hysteresis and the width check,
   * baselines at cy + 6k and cy + 34k, the hint hidden when it does not fit, and the glyph-hugging
   * knockout the dot field reads. app.js calls it whenever the title or hint text changes.
   */
  layoutTitle() {
    const title = this.el.querySelector('.title');
    const hint = this.el.querySelector('.hint');
    const auth = this.el.querySelector('.auth');
    if (!title || !(this.w > 0)) return;
    const widest = (size) => Math.max(this.measure.width('Lighter', titleFont(size)), this.measure.width('Release', titleFont(size)));
    const { win, size } = titlePx(this.w, this.h, this.t, this.memory.titleWin, widest);
    this.memory.titleWin = win;
    const T = size > 0 ? size : win;
    const { k, title: titleOff, hint: hintOff } = titleBaselines(T);
    this.titleK = k;
    const cy = this.h / 2;
    const tFont = titleFont(T);
    const tLine = Math.round(1.2 * T);
    const tm = this.measure.metrics(tFont, tLine);
    title.style.fontSize = `${T}px`;
    title.style.lineHeight = `${tLine}px`;
    title.style.top = `${Math.round((cy + titleOff - tm.top) * 100) / 100}px`;
    title.style.visibility = size > 0 ? '' : 'hidden';
    // The title centres on its ink, not its advance, on whole device pixels.
    const inkShift = size > 0 ? Math.round(this.measure.inkShift(title.textContent, tFont) * this.dpr) / this.dpr : 0;
    title.style.transform = inkShift ? `translateX(${inkShift}px)` : '';
    const hSize = textSize(14, this.t);
    const hFont = metaFont(this.t);
    const hm = this.measure.metrics(hFont, lineBox(hSize));
    // Keep the invitation in sync with the knockout on narrow screens and at large text zoom.
    if (hint?.dataset.home) {
      const choices = [hint.dataset.home, 'Drop, paste or browse', 'Browse'];
      const line = choices.find((s) => this.measure.width(s, hFont) + 40 <= this.w) || '';
      if (hint.textContent !== line) hint.textContent = line;
    }
    const hintText = hint?.textContent || '';
    const hintFits = hintText !== '' && this.measure.width(hintText, hFont) + 40 <= this.w;
    if (hint) {
      hint.style.fontSize = `${hSize}px`;
      hint.style.lineHeight = `${lineBox(hSize)}px`;
      hint.style.top = `${Math.round((cy + hintOff - hm.top) * 100) / 100}px`;
      hint.style.visibility = hintFits ? '' : 'hidden';
    }
    const authOn = auth && !auth.hidden;
    if (authOn) auth.style.top = `${Math.round(cy + hintOff - hm.cap - 3)}px`;

    // The knockout, cached by size, scale and strings; positions are relative to the centre.
    const items = [];
    if (size > 0) items.push({ text: title.textContent, font: tFont, x: inkShift, baseline: titleOff });
    if (hintFits && !(hint?.hidden)) items.push({ text: hintText, font: hFont, x: 0, baseline: hintOff });
    let boxes = [];
    if (authOn) {
      const s = this.el.getBoundingClientRect();
      const a = auth.getBoundingClientRect();
      if (a.width > 0) boxes = [{ x: a.left - s.left - this.w / 2, y: a.top - s.top - cy, w: a.width, h: a.height }];
    }
    const key = `${T}|${this.t}|${inkShift}|${items.map((i) => i.text).join('\n')}|${boxes.map((b) => [b.x, b.y, b.w, b.h].map(Math.round).join(',')).join(';')}|${this.fontsReady}`;
    if (key !== this.knockKey) {
      this.knockKey = key;
      this.knockout = items.length || boxes.length ? buildKnockout(items, boxes, 8 * k) : null;
    }
    this.invalidate();
  }

  /** `fn(dt, now)` runs every frame and returns true while it still animates. */
  animate(fn) {
    this.animators.add(fn);
    this.invalidate();
    return () => this.animators.delete(fn);
  }

  invalidate() {
    if (!this.raf) this.raf = requestAnimationFrame(this.frame);
  }

  // ---- input ----------------------------------------------------------------------------

  dragEnter() {
    this.contract.to(1, !this.motion);
    if (this.session.count > 0) this.dragDim.set(DIM, performance.now(), this.motion ? DIM_MS : REDUCED_FADE);
    this.invalidate();
  }

  dragLeave() {
    this.contract.to(0, !this.motion);
    this.dragDim.set(1, performance.now(), this.motion ? DIM_MS : REDUCED_FADE);
    this.invalidate();
  }

  /** Over IDLE the field recedes to 0.9 while the compartment is open. */
  setRecede(on) {
    this.recede.set(on ? RECEDE : 1, performance.now(), this.motion ? DIM_MS : 0);
    this.invalidate();
  }

  /** Files landed: collapse the field (first drop) and stagger the new tiles in. */
  dropped(firstDrop) {
    const now = performance.now();
    this.contract.to(0, true);
    if (firstDrop) {
      this.collapse.set(1, now, this.motion ? COLLAPSE_MS : REDUCED_FADE);
      this.fieldOpacity.set(0, now, this.motion ? COLLAPSE_MS : REDUCED_FADE);
      this.dropAt = now + (this.motion ? COLLAPSE_MS : 0);
    } else {
      this.dropAt = now;
    }
    this.invalidate();
  }

  /** Back to IDLE (session cleared). */
  reset() {
    for (const t of this.tiles) t.label?.el.remove();
    this.tiles = [];
    this.previews.clear();
    this.selection = null;
    this.hoverIndex = -1;
    this.hoverFrame.hidden = true;
    this.labelsEl.textContent = '';
    this.bandLabels.clear();
    this.bandForms.clear();
    this.tier = IDLE;
    this.layoutKey = '';
    this.mosaicKey = '';
    this.arrKey = '';
    this.percentShown = null;
    const now = performance.now();
    this.collapse.snap(0);
    this.fieldOpacity.snap(1);
    this.shownAt = now;
    this.selFrame.classList.remove('on');
    this.underline.classList.remove('on');
    this.invalidate();
  }

  #local(e) {
    const r = this.el.getBoundingClientRect();
    return [e.clientX - r.left, e.clientY - r.top];
  }

  /**
   * Pointer gestures by `pointerType`: mouse and pen hover; touch has no hover. A press
   * that stays inside the slop (touch 10, pen 6, mouse 4) and is not a long press is a tap,
   * delivered through the following click (`takeTap`) so the file picker keeps user
   * activation. A touch drag scrubs: the tile or square under the finger shows its seam and
   * label. A 400 ms touch press peeks the label in place. A second finger cancels the gesture;
   * the browser keeps pinch-zoom.
   */
  pointerDown(e) {
    if (this.loupe?.open && e.pointerType === 'touch' && this.press && this.press.id !== e.pointerId) {
      // A second finger in the loupe pinches its zoom.
      const [x, y] = this.#local(e);
      this.pinch = { id: e.pointerId, x, y, d0: 0, z0: this.loupe.zoom };
      return;
    }
    if (this.press && this.press.id !== e.pointerId) {
      this.#endPress(true);
      return;
    }
    if (e.button > 0 || e.target.closest?.('button, input, form, a, .ml.pickable')) return;
    const [x, y] = this.#local(e);
    const type = e.pointerType in SLOP ? e.pointerType : 'mouse';
    this.press = { id: e.pointerId, type, x0: x, y0: y, moved: false, long: false, timer: 0 };
    if (type === 'touch') {
      try {
        this.el.setPointerCapture(e.pointerId);
      } catch {
        /* the pointer is already gone */
      }
      if (this.tier !== IDLE) this.press.timer = setTimeout(() => this.#longPress(), LONG_PRESS_MS);
      else this.#lensTo(x, y);
    }
  }

  pointerMove(e) {
    const [x, y] = this.#local(e);
    if (e.pointerType !== 'touch') this.pointerAt = x;
    if (this.loupe?.open) {
      this.#loupeMove(e, x, y);
      return;
    }
    const p = this.press && this.press.id === e.pointerId ? this.press : null;
    if (p && !p.moved && Math.hypot(x - p.x0, y - p.y0) > SLOP[p.type]) {
      p.moved = true;
      clearTimeout(p.timer);
    }
    if (e.pointerType === 'touch') {
      if (!p) return;
      if (this.tier === IDLE) {
        this.#lensTo(x, y);
        return;
      }
      if (p.moved || p.long) {
        this.scrub = { x, y };
        this.#hover(this.hitTest(x, y));
        this.invalidate();
      }
      return;
    }
    if (this.tier === IDLE) {
      this.#lensTo(x, y);
      return;
    }
    this.#hover(this.hitTest(x, y));
  }

  pointerUp(e) {
    if (this.pinch && this.pinch.id === e.pointerId) {
      this.pinch = null;
      return;
    }
    const p = this.press;
    if (!p || p.id !== e.pointerId) return;
    if (!p.moved && !p.long) {
      const [x, y] = this.#local(e);
      this.tap = { x, y, at: performance.now() };
    }
    this.#endPress(false);
  }

  pointerCancel(e) {
    if (this.pinch && this.pinch.id === e.pointerId) this.pinch = null;
    else if (this.press && this.press.id === e.pointerId) this.#endPress(true);
  }

  /** In the loupe the pointer (or the long-pressing finger) moves the divider; two fingers zoom. */
  #loupeMove(e, x, y) {
    const pin = this.pinch;
    const p = this.press;
    if (pin && p?.loupe) {
      if (e.pointerId === pin.id) {
        pin.x = x;
        pin.y = y;
      } else if (e.pointerId === p.id) {
        p.x = x;
        p.y = y;
      }
      const px = p.x ?? p.x0;
      const py = p.y ?? p.y0;
      const d = Math.hypot(pin.x - px, pin.y - py);
      if (!pin.d0) pin.d0 = Math.max(1, d);
      else this.loupe.setZoom(pin.z0 * (d / pin.d0), (pin.x + px) / 2, (pin.y + py) / 2);
      return;
    }
    if (e.pointerType === 'touch' && (!p || p.id !== e.pointerId)) return;
    this.loupe.pointer(x);
  }

  pointerLeave(e) {
    if (e?.pointerType === 'touch' && this.press) return;
    this.pointerAt = NaN;
    this.lensInside = false;
    this.lens.set(0, performance.now(), LENS_RELAX_MS);
    this.#hover(null);
    this.invalidate();
  }

  /** The tap the last pointerup recognised, once; null after a drag, a long press or a pinch. */
  takeTap() {
    const tap = this.tap;
    this.tap = null;
    return tap && performance.now() - tap.at < TAP_MS ? tap : null;
  }

  #endPress(cancel) {
    const p = this.press;
    if (!p) return;
    clearTimeout(p.timer);
    this.press = null;
    this.pinch = null;
    if (p.loupe) this.onPressEnd?.();
    if (cancel) this.tap = null;
    if (p.type === 'touch') {
      this.scrub = null;
      this.lensInside = false;
      this.lens.set(0, performance.now(), LENS_RELAX_MS);
      this.#hover(null);
      this.invalidate();
    }
  }

  #longPress() {
    const p = this.press;
    if (!p || p.moved) return;
    p.long = true;
    if (this.onLongPress?.(this.hitTest(p.x0, p.y0), p.x0, p.y0)) {
      p.loupe = true;
      return;
    }
    this.scrub = { x: p.x0, y: p.y0 };
    this.#hover(this.hitTest(p.x0, p.y0));
    this.invalidate();
  }

  #lensTo(x, y) {
    const first = !this.lensInside && this.lens.current === 0;
    this.lensInside = true;
    this.px.to(x, first || !this.motion);
    this.py.to(y, first || !this.motion);
    this.lens.set(1, performance.now(), 120);
    this.invalidate();
  }

  #hover(hit) {
    const index = hit && hit.type === 'file' ? hit.index : -1;
    if (index === this.hoverIndex) return;
    this.hoverIndex = index;
    if (index < 0) this.hoverUntil = performance.now() + HOVER_RETURN_MS;
    this.invalidate();
  }

  get #mosaicView() {
    return this.tier === MOSAIC || (this.tier !== IDLE && this.arr.compact === true);
  }

  /** What is under a stage point: `{ type: 'file', index, instance? }`, `{ type: 'group', group }`, or null. */
  hitTest(x, y) {
    if (this.tier === IDLE) return null;
    const X = x * this.dpr;
    const Y = y * this.dpr;
    if (!this.#mosaicView) {
      if (!this.arr.spec) return null;
      const i = hitTile(this.arr.spec, this.pw, this.ph, X, Y);
      return i >= 0 && i < this.session.count ? { type: 'file', index: i } : null;
    }
    const landscape = this.arr.orientation === LANDSCAPE;
    const b = hitBand(this.bands, landscape ? X : Y);
    if (b < 0) return null;
    const band = this.bands[b];
    const s = hitSquare(band.grid, X - band.x0, Y - band.y0);
    if (s < 0) return this.tier === MOSAIC && band.id !== OTHER ? { type: 'group', group: band.id } : null;
    return { type: 'file', index: this.#squareFile(band, s), instance: band.inst + s, group: band.id };
  }

  /** Representative file of a square: the active one when several files share it. */
  #squareFile(band, s) {
    const { cells } = this.session;
    const order = this.order;
    const k = band.grid.k;
    const start = band.first + s * k;
    const end = Math.min(start + k, band.first + band.count);
    for (let p = start; p < end; p += 1) if (stateOf(cells[order[p]]) === ACTIVE) return order[p];
    return order[start];
  }

  select(selection) {
    this.selection = selection;
    this.invalidate();
  }

  /** Light up the files a filter matched; null clears it. */
  setHighlight(highlight) {
    this.highlight = highlight;
    this.invalidate();
  }

  /** Show a temporary message in the lower left corner for `ms` milliseconds. */
  showMessage(text, ms) {
    this.message = { text, until: performance.now() + ms };
    clearTimeout(this.msgTimer);
    this.msgTimer = setTimeout(() => this.invalidate(), ms + 10);
    this.invalidate();
  }

  /** Whether a message holds the slot (the Download button yields to it). */
  get messageShowing() {
    return !!this.message && performance.now() < this.message.until && this.tier !== IDLE;
  }

  /** Where the mouse or pen is over the slab (CSS px), or NaN when it is elsewhere. */
  get pointerX() {
    return this.pointerAt;
  }

  /** Line metrics at the active text scale (the loupe's labels share them). */
  labelMetrics() {
    return this.#metrics();
  }

  /** Where file `index` is drawn (stage px): its tile, or its mosaic square; null if hidden. */
  fileRect(index) {
    if (index < 0 || index >= this.session.count) return null;
    if (!this.#mosaicView) {
      const t = this.tiles[index];
      return t ? { x: t.x.value, y: t.y.value, w: t.w.value, h: t.h.value } : null;
    }
    if (!this.order || !this.inverse) return null;
    const p = this.inverse[index];
    const band = this.bands.find((b) => p >= b.first && p < b.first + b.count);
    if (!band) return null;
    const d = this.dpr;
    const r = squareRect(band.grid, Math.floor((p - band.first) / band.grid.k));
    return { x: (band.x0 + r.x) / d, y: (band.y0 + r.y) / d, w: r.w / d, h: r.h / d };
  }

  /**
   * Files left the page or came back (Delete, undo): per-file state follows `remap(old)` → new
   * index or −1, and `restored` (new indices) grow in where they return.
   */
  remap(remap, restored = []) {
    const n = this.session.count;
    const tiles = new Array(Math.min(n, TILE_LIMIT));
    this.tiles.forEach((t, i) => {
      const j = remap(i);
      if (j >= 0 && j < tiles.length) tiles[j] = t;
      else t.label?.el.remove();
    });
    const now = performance.now();
    for (let j = 0; j < tiles.length; j += 1) {
      if (tiles[j]) continue;
      const r = this.rects[Math.min(j, this.rects.length - 1)] || { x: 0, y: 0, w: 0, h: 0 };
      tiles[j] = new TileAnim(r, restored.includes(j) ? now : now - FADE_IN);
    }
    this.tiles = this.tier === MOSAIC ? [] : tiles;
    const previews = new Map();
    for (const [i, p] of this.previews) {
      const j = remap(i);
      if (j >= 0) previews.set(j, p);
    }
    this.previews = previews;
    for (const [i, p] of previews) {
      if (this.tiles[i]) this.tiles[i].cropKey = '';
      this.#upload(i, p);
    }
    const sel = this.selection;
    if (sel?.type === 'file') {
      const j = remap(sel.index);
      this.selection = j >= 0 ? { ...sel, index: j } : null;
    }
    this.hoverIndex = -1;
    this.layoutKey = '';
    this.arrKey = '';
    this.mosaicKey = '';
    this.sentOrder = null;
    this.invalidate();
  }

  /** Arrow-key navigation: tiles row-aware, mosaic squares along the fill order. */
  neighbour(index, dx, dy) {
    const n = this.session.count;
    if (n === 0) return -1;
    if (index < 0) return 0;
    if (!this.#mosaicView) return this.arr.spec ? neighbor(this.arr.spec, index, dx, dy) : index;
    if (!this.order) return index;
    const p = this.inverse[index];
    const band = this.bands.find((b) => p >= b.first && p < b.first + b.count);
    if (!band) return index;
    const { minor, k } = band.grid;
    const landscape = band.grid.order === COL_MAJOR;
    const squares = landscape ? (dx !== 0 ? dx * minor : dy) : dx !== 0 ? dx : dy * minor;
    const q = p + squares * k;
    if (q < 0 || q >= n) return index;
    return this.order[q];
  }

  // ---- previews -------------------------------------------------------------------------

  /** Attach a decoded preview to file `index` (N ≤ 100 only). */
  setPreview(index, preview) {
    this.previews.set(index, preview);
    const t = this.tiles[index];
    if (t) t.cropKey = '';
    this.#upload(index, preview);
    this.invalidate();
  }

  hasPreview(index) {
    return this.previews.has(index);
  }

  #upload(index, p) {
    const r = this.renderer;
    if (!r) return;
    if (p.type === 'luma' && index < r.previewSlots && r.previewEdge > 0) {
      // Keep only the resolution the slab can show at this file count.
      const fitted = fitLuma(p, r.previewEdge);
      if (fitted !== p) this.previews.set(index, fitted);
      r.setPreview(index, fitted.luma, fitted.width, fitted.height);
    }
    if (p.type === 'peaks' && index < r.peakSlots) r.setPeaks(index, p.peaks);
  }

  /**
   * The session's preview long edge: from N and the monitor the session
   * started on, never the window; it only shrinks while the session grows.
   */
  previewEdge() {
    const n = this.session.count;
    if (n === 0 || n > TILE_LIMIT) return 0;
    const sizing = (this.session.previewSizing ??= { screen: screenPixels(), count: 0, edge: 0 });
    if (sizing.count !== n) {
      const edge = previewEdgeFor(n, sizing.screen);
      sizing.edge = sizing.edge ? Math.min(sizing.edge, edge) : edge;
      sizing.count = n;
    }
    return sizing.edge;
  }

  #syncPreviewEdge() {
    const r = this.renderer;
    if (!r) return;
    const edge = this.previewEdge();
    if (r.previewEdge === edge) return;
    let layers = 1;
    for (const [index, p] of this.previews) if (p.type === 'luma') while (layers <= index) layers *= 2;
    r.setPreviewEdge(edge, layers);
    for (const t of this.tiles) t.cropKey = '';
    if (edge > 0) for (const [index, p] of this.previews) this.#upload(index, p);
  }

  // ---- frame ----------------------------------------------------------------------------

  frame(now) {
    this.raf = 0;
    this.frames += 1;
    const dt = this.last ? Math.min(0.05, (now - this.last) / 1000) : 1 / 60;
    this.last = now;
    let busy = false;
    if (this.session.tick(dt)) busy = true;
    for (const fn of this.animators) if (fn(dt, now)) busy = true;

    const tier = tierFor(this.session.count);
    if (tier !== this.tier) this.#setTier(tier);
    this.#arrange();
    this.#syncPreviewEdge();

    const scene = {
      time: now / 1000,
      motion: this.motion ? 1 : 0,
      hair: hairlinePx(this.dpr),
      field: null,
      tiles: this.records.buffer,
      tileCount: 0,
      mosaic: null,
      hoverRect: null,
    };
    if (this.#stepField(dt, now, scene)) busy = true;
    if (this.tier !== IDLE) {
      if (this.#mosaicView) {
        if (this.#buildMosaic(now, scene)) busy = true;
      } else {
        if (this.#buildTiles(now, scene, dt)) busy = true;
        this.session.takeDirty(() => {});
      }
    }
    if (this.renderer) {
      const t0 = performance.now();
      this.renderer.render(scene);
      this.frameTimes.push(performance.now() - t0);
      if (this.frameTimes.length > 240) this.frameTimes.shift();
    }
    if (this.#labels(now)) busy = true;
    // Waveforms were laid out against last frame's label decisions; one that changed redraws.
    if (!busy && this.tier !== IDLE && !this.#mosaicView && this.#clearanceChanged()) busy = true;
    if (busy) this.invalidate();
    else this.last = 0;
  }

  /** Orientation, tier geometry and compact fallback with hysteresis, once per change. */
  #arrange() {
    const n = this.session.count;
    const key = `${n}|${this.w}|${this.h}`;
    if (key === this.arrKey) return;
    this.arrKey = key;
    const was = this.arr;
    this.arr = resolveLayout(n, this.w, this.h, this.memory);
    if (was.orientation !== this.arr.orientation || was.compact !== this.arr.compact) {
      this.mosaicKey = '';
      this.labelsEl.textContent = '';
      for (const t of this.tiles) t.label = null;
      this.bandLabels.clear();
    }
    this.el.dataset.orientation = this.arr.orientation;
  }

  #setTier(tier) {
    const was = this.tier;
    this.tier = tier;
    this.labelsEl.textContent = '';
    for (const t of this.tiles) t.label = null;
    this.bandLabels.clear();
    this.bandForms.clear();
    this.layoutKey = '';
    this.mosaicKey = '';
    this.arrKey = '';
    this.percentShown = null;
    if (tier === MOSAIC) {
      this.tiles = [];
      this.session.allDirty = true;
    }
    if (tier === IDLE && was !== IDLE) this.reset();
    this.el.dataset.tier = tier;
  }

  #stepField(dt, now, scene) {
    let busy = false;
    if (this.contract.step(dt)) busy = true;
    if (this.px.step(dt)) busy = true;
    if (this.py.step(dt)) busy = true;
    const lens = this.lens.sample(now);
    const collapse = this.collapse.sample(now);
    const opacity = this.fieldOpacity.sample(now);
    const recede = this.recede.sample(now);
    if (this.lens.active(now) || this.collapse.active(now) || this.fieldOpacity.active(now) || this.recede.active(now)) busy = true;
    if (opacity <= 0.001) return busy;
    const open = this.motion ? clamp01((now - this.shownAt) / INTRO_MS) : 1;
    if (open < 1) busy = true;
    this.fieldTime += dt;
    const s = this.dpr;
    const pw = this.pw;
    const ph = this.ph;
    const contract = this.contract.value;
    const gather = GATHER * collapse;
    const [rx, ry] = fieldRadii(this.w, this.h).map((r) => r * s * (1 - (1 - DRAG_RADII) * contract));
    const center = [Math.floor(pw / 2) + 0.5, Math.floor(ph / 2) + 0.5];
    const pitch = fieldPitchPx(s);
    const radius = 1.0 * s;
    const clip = (q) => [Math.max(0, q[0]), Math.max(0, q[1]), Math.min(pw, q[2]), Math.min(ph, q[3])];
    const ex = 0.9 * rx * (1 - gather) + radius + 2;
    const ey = 0.9 * ry * (1 - gather) + radius + 2;
    const quad0 = clip([center[0] - ex, center[1] - ey, center[0] + ex, center[1] + ey]);
    const pointer = [this.px.value * s, this.py.value * s];
    const reach = 150 * s + pitch;
    const quad1 = lens > 0.001 ? clip([pointer[0] - reach, pointer[1] - reach, pointer[0] + reach, pointer[1] + reach]) : null;
    const k = this.titleK;
    const ko = this.knockout;
    scene.field = {
      center,
      radii: [rx, ry],
      pointer,
      pitch,
      radius,
      scale: s,
      time: this.fieldTime,
      lens,
      gather,
      alpha: FIELD_ALPHA * (1 + (DRAG_ALPHA_GAIN - 1) * contract),
      fade: opacity * (1 - collapse) * recede,
      intro: 1 - (1 - open) ** 3,
      knockout: ko,
      kbox: ko ? [ko.box[0] + this.w / 2, ko.box[1] + this.h / 2, ko.box[2] + this.w / 2, ko.box[3] + this.h / 2] : [0, 0, 0, 0],
      kOffset: [this.w / 2, this.h / 2],
      knockLo: 4 * k,
      knockHi: 6 * k,
      knockRange: ko ? ko.range : 1,
      quad0,
      quad1: quad1 && quad1[2] > quad1[0] && quad1[3] > quad1[1] ? quad1 : null,
    };
    return busy;
  }

  #tint(groupIndex) {
    if (groupIndex === OTHER) return MISC_TINT;
    return this.schema?.groupByIndex(groupIndex)?.tint || MISC_TINT;
  }

  #buildTiles(now, scene, dt) {
    const s = this.session;
    const n = Math.min(s.count, TILE_LIMIT);
    const spec = this.arr.spec;
    if (!spec) return false;
    let busy = false;
    const pw = this.pw;
    const ph = this.ph;
    const key = `${n}|${pw}|${ph}|${this.dpr}|${spec.rows}`;
    if (key !== this.layoutKey) {
      const countChanged = !this.layoutKey.startsWith(`${n}|`);
      this.layoutKey = key;
      const d = this.dpr;
      this.rectsPx = tileRects(spec, pw, ph);
      this.rects = this.rectsPx.map((r) => ({ x: r.x / d, y: r.y / d, w: r.w / d, h: r.h / d }));
      const fresh = n - this.tiles.length;
      const startAt = Math.max(now, this.dropAt);
      for (let i = this.tiles.length; i < n; i += 1) {
        const born = startAt + (this.motion ? staggerDelay(i - (n - fresh), fresh) : 0);
        this.tiles.push(new TileAnim(this.rects[i], born));
      }
      // A resize snaps (the content follows the window edge); new files reflow on the spring.
      const snap = !this.motion || !countChanged;
      this.tiles.forEach((t, i) => {
        const r = this.rects[i];
        t.x.to(r.x, snap);
        t.y.to(r.y, snap);
        t.w.to(r.w, snap);
        t.h.to(r.h, snap);
      });
      this.#decidePercent();
      this.onLayout();
    }

    const sel = this.selection;
    const dragDim = this.dragDim.sample(now);
    if (this.dragDim.active(now)) busy = true;
    const records = this.records;
    records.reset();
    for (let i = 0; i < n; i += 1) {
      const t = this.tiles[i];
      for (const sp of [t.x, t.y, t.w, t.h]) if (sp.step(dt)) busy = true;
      const x = t.x.value;
      const y = t.y.value;
      const w = t.w.value;
      const h = t.h.value;
      const v = s.cells[i];
      const state = tileState(v);
      const value = valueOf(v);
      const g = groupOf(v);
      const kind = kindForGroup(g);
      const single = s.batchOf(i)?.kind === 'single';

      if (state !== t.state) {
        if ((state === T_DONE || state === T_OPTIMAL) && t.state >= 0 && t.state < T_DONE) t.countStart = now;
        t.state = state;
      }
      let target = t.frontTarget;
      if (state === T_ACTIVE) target = single ? 0 : value / 100;
      else if (state === T_DONE || state === T_OPTIMAL) target = 1;
      else if (state === T_QUEUED) target = 0;
      if (target !== t.frontTarget) {
        const jump = Math.abs(target - t.frontTarget);
        t.front.set(target, now, this.motion ? (jump > 0.25 ? COUNT_UP_MS : 160) : 0);
        t.frontTarget = target;
      }
      const front = t.front.sample(now);
      if (t.front.active(now)) busy = true;

      const preview = this.previews.get(i);
      const develop = kind === KIND_VISUAL && (state === T_ACTIVE || ((state === T_DONE || state === T_OPTIMAL) && front < 0.999));
      if ((develop && scene.motion) || showActivity(scene.motion, state, w, h)) busy = true;
      const appear = this.motion ? clamp01((now - t.born) / FADE_IN) : 1;
      if (appear < 1) busy = true;

      const dimTarget = sel && sel.type === 'group' && sel.group !== g ? DIM : 1;
      t.dim.set(dimTarget, now, this.motion ? DIM_MS : REDUCED_FADE);
      const opacity = t.dim.sample(now) * dragDim;
      if (t.dim.active(now)) busy = true;

      let layer = NONE;
      let peaks = NONE;
      let aspect = 0.75;
      const edge = this.renderer?.previewEdge || 0;
      if (preview?.type === 'luma' && edge > 0 && i < this.renderer.previewSlots) {
        // The veil is keyed by the tile aspect bucket, so a resize never recomputes it per px.
        const bucket = Math.round(32 * Math.log(Math.max(1, w) / Math.max(1, h)));
        const ck = `${bucket}|${edge}|${preview.width}x${preview.height}`;
        if (ck !== t.cropKey) {
          t.cropKey = ck;
          const c = coverCrop(preview, w / Math.max(1, h));
          t.veil = veilFor(preview, c, Math.min(1, LABEL_BAND / Math.max(1, h)));
          // Atlas UVs: the preview sits in the layer's top-left corner; inset half a texel so
          // linear filtering never reads the unused part of the layer.
          t.crop = [(c[0] * preview.width + 0.5) / edge, (c[1] * preview.height + 0.5) / edge, (c[2] * preview.width - 1) / edge, (c[3] * preview.height - 1) / edge];
        }
        layer = i;
      } else if (preview?.type === 'peaks' && i < (this.renderer?.peakSlots ?? 0)) {
        peaks = i * 64;
      }
      if (kind === KIND_DOC) aspect = preview?.type === 'page' ? preview.aspect : defaultPageAspect(s.names[i] || '');

      const rp = this.rectsPx[i];
      const right = rp && rp.x + rp.w < pw ? 1 : 0;
      const bottom = rp && rp.y + rp.h < ph ? 2 : 0;
      const selected = sel && sel.type === 'file' && sel.index === i;
      const lit = !!this.highlight?.files.has(i);
      const pitch = develop ? Math.round(halftonePitch(w, h) * this.dpr) / this.dpr : 0;
      t.clearance = kind === KIND_AUDIO ? this.#labelClearance(t, x, y, w, h) : undefined;
      records.push({
        x,
        y,
        w,
        h,
        crop: t.crop,
        tint: this.#tint(g),
        opacity,
        front: kind === KIND_VISUAL || kind === KIND_DOC || kind === KIND_AUDIO || state === T_ACTIVE ? front : 0,
        appear,
        pulse: decayOf(v) / DECAY_MAX,
        develop: pitch,
        veil: Math.min(1, (preview?.type === 'luma' ? t.veil : 0.5) * (lit ? LIT : 1)),
        seed: hashOf(v) / 255,
        aspect,
        frame: lit || (selected && this.focused) ? 1 : selected ? 0.35 : 0,
        pip: this.pips?.has(i) ? 1 : 0,
        focus: selected && this.focused ? 1 : 0,
        seams: right | bottom,
        label: t.clearance ?? 0,
        kind: kind === KIND_VISUAL ? 0 : kind === KIND_DOC ? 1 : kind === KIND_AUDIO ? 2 : 3,
        state,
        layer,
        peaks,
      });
    }
    if (this.hoverIndex >= 0 && this.hoverIndex < n) {
      const t = this.tiles[this.hoverIndex];
      scene.hoverRect = { x: t.x.value, y: t.y.value, w: t.w.value, h: t.h.value };
    }
    scene.tiles = records.buffer;
    scene.tileCount = records.count;
    return busy;
  }

  /**
   * Height reserved for a label at the bottom of the tile. This matches the
   * full label's line or two-line block for N ≤ 2, `B + cap + 9` while percent labels show, plus
   * the safe-area lift of a bottom-row tile. A waveform that would reach it moves above it.
   */
  #labelClearance(t, x, y, w, h) {
    const lm = this.#metrics();
    let need = 0;
    if (this.tier === SINGLE || this.tier === DUAL) {
      const form = t.form ?? 0;
      need = form === FULL_FORMS ? 0 : form === 0 || form === 4 ? lm.needLine : lm.needBlock;
    } else if ((this.tier === ROW || this.tier === GRID) && this.percentShown) {
      need = lm.B + lm.meta.cap + 9;
    }
    return need > 0 ? need + this.#edges(x, y, w, h).b : 0;
  }

  #clearanceChanged() {
    return this.tiles.some((t) => t.clearance !== undefined && t.clearance !== this.#labelClearance(t, t.x.value, t.y.value, t.w.value, t.h.value));
  }

  /** The fill order the bands read: the session's, merged for an Other band, or identity (compact). */
  #fillOrder(bands, compact) {
    const s = this.session;
    if (compact) {
      if (this.identity.length < s.count) this.identity = Uint32Array.from({ length: Math.max(s.count, 128) }, (_, i) => i);
      this.order = this.identity;
      this.inverse = this.identity;
      return;
    }
    const other = bands.find((b) => b.id === OTHER);
    if (!other) {
      this.order = s.order;
      this.inverse = s.inverse;
      return;
    }
    // Keep the kept groups' runs in band order, then the merged groups' runs (contiguous Other).
    const byId = new Map(s.groups.map((g) => [g.id, g]));
    const order = new Uint32Array(s.count);
    let p = 0;
    const copy = (g) => {
      order.set(s.order.subarray(g.first, g.first + g.count), p);
      const first = p;
      p += g.count;
      return first;
    };
    for (const b of bands) if (b.id !== OTHER) b.first = copy(byId.get(b.id));
    other.first = p;
    for (const id of other.members) copy(byId.get(id));
    const inverse = new Uint32Array(s.count);
    for (let q = 0; q < s.count; q += 1) inverse[order[q]] = q;
    this.order = order;
    this.inverse = inverse;
  }

  #buildMosaic(now, scene) {
    const s = this.session;
    const compact = this.tier !== MOSAIC;
    let busy = false;
    if (!compact) {
      if (s.orderDirty && (now - this.orderAt >= MOSAIC_ORDER_MS || !s.live)) {
        s.ensureOrder();
        this.orderAt = now;
      } else if (s.orderDirty) {
        busy = true;
      }
    }
    const pw = this.pw;
    const ph = this.ph;
    const key = `${pw}|${ph}|${this.dpr}|${s.structure}|${this.arr.orientation}|${compact}|${s.count}`;
    if (key !== this.mosaicKey) {
      this.mosaicKey = key;
      const landscape = this.arr.orientation === LANDSCAPE;
      const order = landscape ? COL_MAJOR : ROW_MAJOR;
      const L = landscape ? pw : ph;
      let groups;
      if (compact) {
        const first = s.count > 0 ? groupOf(s.cells[0]) : 0;
        let same = true;
        for (let i = 1; i < s.count; i += 1) if (groupOf(s.cells[i]) !== first) same = false;
        groups = [{ id: same ? first : OTHER, first: 0, count: s.count }];
      } else {
        groups = s.groups.map((g) => ({ ...g }));
      }
      const bands = groups.length <= 1 ? groups.map((g) => ({ ...g, start: 0, end: L })) : bandLayout(groups, L, this.dpr);
      this.#fillOrder(bands, compact);
      let inst = 0;
      const d = this.dpr;
      for (const b of bands) {
        const bw = landscape ? b.end - b.start : pw;
        const bh = landscape ? ph : b.end - b.start;
        b.grid = mosaicGrid(bw, bh, b.count, d, order);
        b.x0 = landscape ? b.start : 0;
        b.y0 = landscape ? 0 : b.start;
        b.rect = { x: b.x0 / d, y: b.y0 / d, w: bw / d, h: bh / d };
        b.inst = inst;
        inst += b.grid.squares;
      }
      this.bands = bands;
      this.sentOrder = null;
      this.onLayout();
    }
    if (this.renderer) {
      // The order goes up whenever it is new to this renderer: after a regroup, a session swap or
      // a renderer change (the first order is often computed before the renderer exists).
      let sentOrder = this.sentOrder === this.order;
      s.takeDirty((from, to) => {
        this.renderer.setCells(s.cells, s.count, from, to, sentOrder ? null : this.order);
        sentOrder = true;
      });
      if (!sentOrder) this.renderer.setCells(s.cells, s.count, 0, 0, this.order);
      this.sentOrder = this.order;
    }
    const recs = this.bandRecords;
    recs.reset();
    const sel = this.selection;
    const dragDim = this.dragDim.sample(now);
    if (this.dragDim.active(now)) busy = true;
    for (const b of this.bands) {
      let dim = this.bandDims.get(b.id);
      if (!dim) {
        dim = new Tween(1);
        this.bandDims.set(b.id, dim);
      }
      dim.set(sel && sel.type === 'group' && sel.group !== b.id ? DIM : 1, now, this.motion ? DIM_MS : REDUCED_FADE);
      const opacity = dim.sample(now) * dragDim;
      if (dim.active(now)) busy = true;
      const lift = !!this.highlight && (this.highlight.groups.has(b.id) || (b.id === OTHER && b.members.some((id) => this.highlight.groups.has(id))));
      recs.push({ x: b.x0 + b.grid.ox, y: b.y0 + b.grid.oy, grid: b.grid, start: b.start, end: b.end, first: b.first, count: b.count, tint: this.#tint(b.id), opacity, lift });
    }
    if (s.activeCount > 0 && scene.motion) busy = true;
    if (s.pulses.size > 0) busy = true;
    scene.mosaic = { squares: recs.squares, bands: recs.buffer, bandCount: recs.count };
    return busy;
  }

  // ---- labels ---------------------------------------------------------------------------

  /** Position text baselines at the current font scale. */
  #metrics() {
    const t = this.t;
    const key = `${t}|${this.fontsReady}`;
    if (this.lm?.key === key) return this.lm;
    const body = { font: bodyFont(t), size: textSize(15, t), lb: lineBox(textSize(15, t)) };
    const meta = { font: metaFont(t), size: textSize(14, t), lb: lineBox(textSize(14, t)) };
    Object.assign(body, this.measure.metrics(body.font, body.lb));
    Object.assign(meta, this.measure.metrics(meta.font, meta.lb));
    const B = labelBaseline(t);
    const below = Math.max(meta.lb - meta.top, body.lb - body.top);
    const need = labelBlockHeights(t, body.cap);
    this.lm = {
      key,
      body,
      meta,
      B,
      second: secondLine(t),
      // Tile heights the one- and two-line blocks need (43 / 61 at t = 1).
      needLine: need.line,
      needBlock: need.block,
      // A meta line's box bottom when its baseline is B above the edge.
      metaBottom: B - (meta.lb - meta.top),
      // A mixed body + meta line (flex baseline) with its baseline B above the edge.
      lineBottom: B - below,
      below,
      // Gap between a body line and the meta line under it, so the baselines are secondLine apart.
      gap: secondLine(t) - (body.lb - body.top) - meta.top,
      // Height of a two-line block above the edge, ink included.
      block: B + secondLine(t) + body.cap,
      errorW: this.measure.width('Error', meta.font),
      pctW: this.measure.width(PROGRESS_REFERENCE, meta.font),
      gapW: this.measure.width('  ', meta.font),
    };
    this.labelsEl.style.setProperty('--label-gap', `${this.lm.gap}px`);
    this.labelsEl.style.setProperty('--body-fs', `${textSize(15, t)}px`);
    this.labelsEl.style.setProperty('--meta-fs', `${textSize(14, t)}px`);
    this.labelsEl.style.setProperty('--body-lb', `${body.lb}px`);
    this.labelsEl.style.setProperty('--meta-lb', `${meta.lb}px`);
    return this.lm;
  }

  #labels(now) {
    let busy = false;
    const lm = this.#metrics();
    const msg = this.#message(now, lm);
    const hovered = this.hoverIndex >= 0 ? this.hoverIndex : now < this.hoverUntil ? this.hoverShown : -1;
    if (now < this.hoverUntil) busy = true;
    if (this.hoverIndex >= 0) this.hoverShown = this.hoverIndex;
    const tiny = this.h < 72; // Hide labels below 72 px.
    this.labelsEl.classList.toggle('none', tiny);
    if (this.tier === SINGLE || this.tier === DUAL) {
      if (!this.arr.compact) for (let i = 0; i < this.tiles.length; i += 1) if (this.#fullLabel(i, now, lm)) busy = true;
    } else if ((this.tier === ROW || this.tier === GRID) && !this.arr.compact) {
      let slot;
      if (msg) {
        this.#slot(now, lm, -1, false);
        slot = { box: msg };
      } else slot = this.#slot(now, lm, hovered, !this.percentShown);
      for (let i = 0; i < this.tiles.length; i += 1) if (this.#percentLabel(i, now, lm, slot)) busy = true;
    } else if (this.#mosaicView) {
      if (this.bands.length <= 1) {
        // Bands that merged into one (the server regrouped files) take their labels with them.
        for (const [key, L] of this.bandLabels) {
          if (key === 'slot') continue;
          L.el.remove();
          this.bandLabels.delete(key);
        }
        this.#slot(now, lm, msg ? -1 : hovered, !msg);
      } else this.#bandLabels(lm, hovered);
    }
    this.#yieldToMessage(msg);
    this.#selectionMarks();
    return busy;
  }

  /**
   * The transient message: one body line in the bottom-left slot, cut with `…` at W − 40,
   * hidden while the slot is shorter than a line and under the loupe. Returns its ink box.
   */
  #message(now, lm) {
    const m = this.message;
    const on = !!m && now < m.until && this.tier !== IDLE && this.h >= lm.needLine && !this.loupe?.open;
    const el = this.msgEl;
    if (!on) {
      el.classList.remove('on');
      return null;
    }
    const { left, right, bottom: lift } = this.safe;
    const room = Math.max(0, this.w - 2 * INSET - left - right);
    if (el.textContent !== m.text) el.textContent = m.text;
    el.style.left = `${INSET + left}px`;
    el.style.bottom = `${lm.B - (lm.body.lb - lm.body.top) + lift}px`;
    el.style.maxWidth = `${room}px`;
    el.style.font = lm.body.font;
    el.style.lineHeight = `${lm.body.lb}px`;
    el.classList.add('on');
    const w = Math.min(room, this.measure.width(m.text, lm.body.font));
    const base = this.h - lift - lm.B;
    return { x: INSET + left, y: base - lm.body.cap, w, h: lm.body.cap + 0.3 * lm.body.size };
  }

  /** Full and band labels meeting the message's box fade out while it shows. */
  #yieldToMessage(msg) {
    if (!msg && !this.msgYield) return;
    this.msgYield = !!msg;
    const lm = this.#metrics();
    const side = Math.max(SLOT_CLEAR, 2 * lm.gapW);
    const zone = msg && { x: msg.x - side, y: msg.y - SLOT_CLEAR, w: msg.w + 2 * side, h: msg.h + 2 * SLOT_CLEAR };
    const host = msg ? this.el.getBoundingClientRect() : null;
    const slot = this.bandLabels.get('slot')?.el;
    for (const node of this.labelsEl.children) {
      if (node === slot) continue;
      let hit = false;
      if (zone) {
        const r = node.getBoundingClientRect();
        hit = r.width > 0 && intersects({ x: r.left - host.left, y: r.top - host.top, w: r.width, h: r.height }, zone);
      }
      node.classList.toggle('yield-msg', hit);
    }
  }

  #pct(t, value, now) {
    if (!this.motion) return value;
    const p = clamp01((now - t.countStart) / COUNT_UP_MS);
    return Math.round(value * easeOutQuint(p));
  }

  /** Status text and tone of file `i` for its label: `−42%`, `42%` while active, `···`, `Error`. */
  #status(i, t, now) {
    const s = this.session;
    const v = s.cells[i];
    const state = tileState(v);
    const single = s.batchOf(i)?.kind === 'single';
    const size = s.sizes[i];
    const out = s.outs[i] >= 0 ? s.outs[i] : size * (1 - valueOf(v) / 100);
    let text = '···';
    let tone = 'muted';
    let counting = false;
    if (state === T_ACTIVE && !single) {
      text = `${valueOf(v)}%`;
      tone = 'ink';
    } else if (state === T_DONE) {
      // Exact sizes win over the cell's estimate, so the percent never contradicts them.
      const pct = size > 0 && s.outs[i] >= 0 ? savingsPercent(size, out) : valueOf(v);
      const shown = t ? this.#pct(t, pct, now) : pct;
      counting = shown !== pct;
      text = out > size ? formatChange(size, out) : formatPercent(shown);
      tone = pct > 0 ? 'save' : 'muted';
    } else if (state === T_OPTIMAL) {
      text = '0%';
    } else if (state === T_ERROR) {
      text = 'Error';
    }
    const known = size >= 0 && state !== T_ERROR;
    const before = known ? formatBytes(size) : '';
    const after = known && state === T_DONE ? formatBytes(out) : '';
    return { text, tone, counting, state, before, after, sizes: after ? `${before} ${ARROW} ${after}` : before };
  }

  #hitsZone(box) {
    if (!box) return false;
    for (const z of this.zones) if (intersects(box, z)) return true;
    return false;
  }

  /** Safe-area insets a label in this rect needs beyond the 20 px inset (edges of the slab only). */
  #edges(x, y, w, h) {
    return {
      l: x < 0.5 ? this.safe.left : 0,
      r: x + w > this.w - 0.5 ? this.safe.right : 0,
      b: y + h > this.h - 0.5 ? this.safe.bottom : 0,
    };
  }

  /** Text and controls stay inside `max(20, env(safe-area-inset-*) + 9)`. */
  setSafe(left, right, bottom, page = false) {
    const extra = (v) => Math.max(0, v - INSET);
    const next = { left: extra(left), right: extra(right), bottom: extra(bottom) };
    if (next.left === this.safe.left && next.right === this.safe.right && next.bottom === this.safe.bottom && page === this.page) return;
    this.safe = next;
    this.page = page;
    for (const t of this.tiles) if (t.label) t.label.pos = '';
    for (const L of this.bandLabels.values()) L.pos = '';
    this.invalidate();
  }

  /** Full labels for N ≤ 2: forms 0-5 with 8 px hysteresis, priority status > name > sizes. */
  #fullLabel(i, now, lm) {
    const t = this.tiles[i];
    if (!t.label) {
      const el = document.createElement('div');
      el.className = 'tl full';
      el.innerHTML = '<div class="l1"><span class="name"></span></div><div class="l2"><span class="sizes"></span><span class="pct"></span></div>';
      this.labelsEl.append(el);
      const pct = el.querySelector('.pct');
      t.label = { el, l1: el.querySelector('.l1'), name: el.querySelector('.name'), sizes: el.querySelector('.sizes'), pct, roll: new Roll(pct, () => this.motion), key: '', pos: '' };
    }
    const L = t.label;
    const st = this.#status(i, t, now);
    const e = this.#edges(t.x.value, t.y.value, t.w.value, t.h.value);
    const w = t.w.value - e.l - e.r;
    const h = t.h.value - e.b;
    const name = this.session.names[i] || `File ${i + 1}`;
    const m = {
      w,
      h,
      name: this.measure.width(name, lm.body.font),
      name10: this.measure.width(truncateMiddleChars(name, 10), lm.body.font),
      sizes: this.measure.width(st.sizes, lm.meta.font),
      after: this.measure.width(st.after || st.before, lm.meta.font),
      pct: this.measure.width(st.state === T_ACTIVE ? PROGRESS_REFERENCE : st.text, lm.meta.font),
      gap: lm.gapW,
      line: lm.needLine,
      block: lm.needBlock,
    };
    const x0 = t.x.value + e.l + INSET;
    const form = fullLabelFormClear(m, t.form, (f) => this.#hitsZone(this.#fullInk(m, f, x0, t.y.value + h, lm)));
    if (form !== t.form) {
      t.form = form;
      L.key = '';
    }
    const room = w - 2 * INSET;
    const key = `${form}|${st.text}|${st.tone}|${st.sizes}|${Math.round(w)}|${this.fontsReady}|${this.t}`;
    if (key !== L.key) {
      L.key = key;
      L.el.dataset.form = String(form);
      L.pct.className = `pct ${st.tone}${st.text === '···' ? ' queued' : ''}`;
      L.roll.set(st.text, !st.counting);
      if (form === 0) {
        L.sizes.textContent = st.sizes ? `${st.sizes}  ` : '';
        L.name.textContent = name;
      } else if (form >= 1 && form <= 3) {
        const second = form === 1 ? st.sizes : st.after || st.before;
        L.sizes.textContent = second ? `${second}  ` : '';
        let shown = this.measure.fit(name, lm.body.font, room);
        // Form 3 keeps at least ten characters of the name.
        if (form === 3 && Array.from(shown).length < 11) shown = truncateMiddleChars(name, 10);
        L.name.textContent = shown;
      } else {
        L.sizes.textContent = '';
        L.name.textContent = '';
      }
    }
    const x = x0;
    const bottom = this.h - (t.y.value + h) + (form === 0 ? lm.lineBottom : lm.metaBottom);
    const pos = `${x},${bottom}`;
    if (pos !== L.pos) {
      L.pos = pos;
      L.el.style.left = `${x}px`;
      L.el.style.bottom = `${bottom}px`;
    }
    L.el.style.opacity = form >= FULL_FORMS ? '0' : t.dim.current < 1 ? String(t.dim.current) : '';
    return st.counting;
  }

  /**
   * Ink box of a full label in `form`: bottom-left from `x`, baselines above `bottom`;
   * as `Tile::full_ink` on the desktop.
   */
  #fullInk(m, form, x, bottom, lm) {
    let w1;
    let w2 = 0;
    switch (form) {
      case 0:
        w1 = m.name + m.gap + m.sizes + m.gap + m.pct;
        break;
      case 1:
        w1 = m.name;
        w2 = m.sizes + m.gap + m.pct;
        break;
      case 2:
        w1 = m.name;
        w2 = m.after + m.gap + m.pct;
        break;
      case 3:
        w1 = Math.min(m.name10, m.w - 2 * INSET);
        w2 = m.after + m.gap + m.pct;
        break;
      case 4:
        w1 = m.pct;
        break;
      default:
        return null;
    }
    const b2 = bottom - lm.B;
    const top = form >= 1 && form <= 3 ? b2 - lm.second - lm.body.cap : b2 - lm.body.cap;
    return { x, y: top, w: Math.max(w1, w2), h: b2 + 0.3 * lm.meta.size - top };
  }

  /** One percent-label decision per layout, from the smallest tile of the layout. */
  #decidePercent() {
    const spec = this.arr.spec;
    if (!spec || spec.n < 3 || !this.rectsPx) {
      this.percentShown = null;
      return;
    }
    const lm = this.#metrics();
    const smallest = smallestTile(this.rectsPx, this.dpr);
    this.percentShown = percentLabelsFit(smallest.w, smallest.h, lm.errorW, lm.B, lm.meta.cap, this.percentShown);
  }

  #percentLabel(i, now, lm, slot) {
    const t = this.tiles[i];
    if (!this.percentShown) {
      if (t.label) {
        t.label.el.remove();
        t.label = null;
      }
      return false;
    }
    if (!t.label) {
      const el = document.createElement('div');
      el.className = 'tl narrow';
      const pct = document.createElement('span');
      pct.className = 'pct';
      el.append(pct);
      this.labelsEl.append(el);
      t.label = { el, pct, roll: new Roll(pct, () => this.motion), key: '', pos: '' };
    }
    const L = t.label;
    const st = this.#status(i, t, now);
    const key = `${st.text}|${st.tone}`;
    if (key !== L.key) {
      L.key = key;
      L.pct.className = `pct ${st.tone}${st.text === '···' ? ' queued' : ''}`;
      L.roll.set(st.text, !st.counting);
    }
    // Bottom-centre, 6 px clear of the seams. At a screen edge (Page mode) the label moves in only
    // as far as `max(20, env + 9)` needs: under a notch that is a hard bound (a tile it
    // narrows below `Error` drops its label); at a plain 20 px page margin the inner seam wins.
    const e = this.#edges(t.x.value, t.y.value, t.w.value, t.h.value);
    const atL = t.x.value < 0.5 && (this.page || e.l > 0);
    const atR = t.x.value + t.w.value > this.w - 0.5 && (this.page || e.r > 0);
    const lo = t.x.value + (atL ? INSET + e.l : PCT_CLEAR);
    const hi = t.x.value + t.w.value - (atR ? INSET + e.r : PCT_CLEAR);
    const edge = e.l + e.r > 0;
    // Percentages keep one position while they count (`100%` is the widest); `Error` is wider.
    const half = Math.max(this.measure.width(st.text, lm.meta.font), lm.pctW) / 2;
    const centre = t.x.value + t.w.value / 2;
    const seamL = t.x.value + PCT_CLEAR + half;
    const seamR = t.x.value + t.w.value - PCT_CLEAR - half;
    const cx = atL || atR ? Math.max(seamL, Math.min(seamR, Math.min(Math.max(centre, lo + half), hi - half))) : centre;
    const bottom = this.h - (t.y.value + t.h.value) + lm.metaBottom + e.b;
    const pos = `${cx},${bottom}`;
    if (pos !== L.pos) {
      L.pos = pos;
      L.el.style.left = `${cx}px`;
      L.el.style.bottom = `${bottom}px`;
    }
    const w = Math.max(this.measure.width(st.text, lm.meta.font), lm.errorW);
    const box = { x: cx - w / 2, y: t.y.value + t.h.value - e.b - lm.B - lm.meta.cap, w, h: lm.B + lm.meta.cap };
    // Labels meeting the slot's clearance yield while it shows a file; chrome zones hide them.
    const side = Math.max(SLOT_CLEAR, 2 * lm.gapW);
    const yieldSlot = slot && slot.box && intersects(box, { x: slot.box.x - side, y: slot.box.y - SLOT_CLEAR, w: slot.box.w + 2 * side, h: slot.box.h + 2 * SLOT_CLEAR });
    // A tile the safe area narrows (notch) or shortens (home indicator) below the decision's
    // minimum drops its own label rather than pressing it against the seam above.
    const narrowed = (edge && hi - lo < lm.errorW) || (e.b > 0 && t.h.value - e.b < lm.B + lm.meta.cap + 9);
    const hidden = this.#hitsZone(box) || yieldSlot || narrowed;
    L.el.classList.toggle('yield', !!hidden);
    const dim = t.dim.current;
    L.el.style.opacity = !hidden && dim < 1 ? String(dim) : '';
    return st.counting;
  }

  /** The slab's bottom-left slot: the hovered or scrubbed file, else the aggregate label. */
  #slot(now, lm, hovered, aggregate) {
    const s = this.session;
    let L = this.bandLabels.get('slot');
    if (!L) {
      L = this.#makeLabel('slot', false);
    }
    const showFile = hovered >= 0 && hovered < s.count;
    const visible = aggregate || showFile;
    if (!visible) {
      L.el.style.opacity = '0';
      return null;
    }
    const { left, right, bottom: lift } = this.safe;
    const area = { x: left, y: 0, w: this.w - left - right, h: this.h - lift };
    const room = area.w - 2 * INSET;
    // A finger near the label's baseline moves it to the bottom-right.
    const shift = !!this.scrub && Math.abs(this.scrub.y - (this.h - lm.B)) < LABEL_SHIFT_PX;
    L.el.classList.toggle('shift', shift);
    let mainInk = null;
    let altInk = null;
    if (aggregate) {
      this.#fillAggregate(L, `${formatCount(s.count)} ${s.count === 1 ? 'file' : 'files'}`, s.totals(), false, room, lm);
      mainInk = this.#pairForm(L, 'main', area, shift, lm);
    }
    if (showFile) {
      this.#fillFile(L, hovered, room, lm);
      altInk = this.#pairForm(L, 'alt', area, shift, lm);
    }
    L.el.classList.toggle('hovering', showFile && (this.hoverIndex >= 0 || now < this.hoverUntil) && aggregate);
    L.el.classList.toggle('alone', showFile && !aggregate);
    const bottom = lm.metaBottom + lift;
    if (L.pos !== `${bottom}|${shift}|${left}|${right}`) {
      L.pos = `${bottom}|${shift}|${left}|${right}`;
      L.el.style.left = shift ? 'auto' : `${INSET + left}px`;
      L.el.style.right = shift ? `${INSET + right}px` : '';
      L.el.style.bottom = `${bottom}px`;
    }
    L.el.style.opacity = visible ? '' : '0';
    const box = showFile ? altInk : null;
    return box ? { box } : null;
  }

  /**
   * Apply the slot layout for the main or alternate pair of lines.
   * Return its ink bounds, or null if hidden.
   */
  #pairForm(L, which, area, shift, lm) {
    const widths = which === 'main' ? L.mainWidths : L.altWidths;
    const ink = (form, short) => this.#pairInk(area, widths, form, short, shift, lm);
    const current = which === 'main' ? L.mainForm : L.altForm;
    const f = slotForm(area.w, area.h, widths, lm.B, lm.second, lm.body.cap, lm.needLine, current, (form, short) => this.#hitsZone(ink(form, short)));
    if (which === 'main') L.mainForm = f;
    else L.altForm = f;
    this.#applyPairForm(which === 'main' ? L.main : L.alt, area, f, lm);
    return f.form < BAND_FORMS ? ink(f.form, f.short) : null;
  }

  /**
   * Shows `layer` in form `{ form, short }`. The label box is placed for L2: its bottom is the
   * meta line box under the bottom baseline. L1 is one mixed line (box bottom `below` under its
   * baseline) with its baseline at the area's centre + cap/2, so the layer lifts by the difference.
   */
  #applyPairForm(layer, area, { form, short }, lm) {
    layer.dataset.form = String(form);
    layer.classList.toggle('short', short);
    const l2Baseline = area.y + area.h - lm.B;
    const l1Baseline = Math.round(area.y + area.h / 2 + lm.body.cap / 2);
    const lift = form === 1 ? l2Baseline + (lm.B - lm.metaBottom) - (l1Baseline + lm.below) : 0;
    const transform = lift ? `translateY(${-lift}px)` : '';
    if (layer.style.transform !== transform) layer.style.transform = transform;
  }

  /** Ink box of a line pair in `area` in `form` (as `block_ink` on the desktop). */
  #pairInk(area, m, form, short, shift, lm) {
    const sizes = short ? 0 : m.sizes;
    const second = sizes + (sizes > 0 && m.pct > 0 ? m.gap : 0) + m.pct;
    let box;
    if (form === 0) {
      const b2 = area.y + area.h - lm.B;
      const top = (second > 0 ? b2 - lm.second : b2) - lm.body.cap;
      box = { y: top, w: Math.max(m.title, second), h: b2 + 0.3 * lm.meta.size - top };
    } else if (form === 1) {
      const b = Math.round(area.y + area.h / 2 + lm.body.cap / 2);
      box = { y: b - lm.body.cap, w: m.title + (m.pct > 0 ? m.gap + m.pct : 0), h: lm.body.cap + 0.3 * lm.body.size };
    } else {
      return null;
    }
    box.x = shift ? area.x + area.w - INSET - box.w : area.x + INSET;
    return box;
  }

  #makeLabel(key, pickable) {
    const el = document.createElement('div');
    el.className = 'ml';
    el.innerHTML =
      '<div class="main"><div class="t1"></div><div class="t2"><span class="sizes"></span><span class="pct"></span></div></div><div class="alt"><div class="t1"></div><div class="t2"><span class="sizes"></span><span class="pct"></span></div></div>';
    if (pickable) {
      el.dataset.group = String(key);
      el.classList.add('pickable');
    }
    this.labelsEl.append(el);
    const q = (sel) => el.querySelector(sel);
    const none = { title: 0, sizes: 0, pct: 0, gap: 0 };
    const L = {
      el,
      main: q('.main'),
      alt: q('.alt'),
      t1: q('.main .t1'),
      sizes: new Roll(q('.main .sizes'), () => this.motion),
      pct: q('.main .pct'),
      pctRoll: new Roll(q('.main .pct'), () => this.motion),
      a1: q('.alt .t1'),
      a2s: q('.alt .sizes'),
      a2p: q('.alt .pct'),
      pos: '',
      hoverKey: '',
      mainWidths: none,
      altWidths: none,
      mainForm: null,
      altForm: null,
    };
    this.bandLabels.set(key, L);
    return L;
  }

  #fillAggregate(L, title, totals, multi, maxW, lm) {
    const { inTotal, after, finished } = totals;
    const pct = savingsPercent(inTotal, after);
    const t1 = this.measure.fit(title, lm.body.font, maxW);
    if (L.t1.textContent !== t1) L.t1.textContent = t1;
    let sizes;
    let pctText;
    if (finished === 0) {
      sizes = multi ? '' : formatBytes(inTotal);
      pctText = '···';
      L.pct.className = 'pct muted queued';
      L.sizes.set(sizes ? `${sizes}  ` : '', false);
      L.pctRoll.set(pctText, false);
    } else {
      sizes = multi ? '' : `${formatBytes(inTotal)} ${ARROW} ${formatBytes(after)}`;
      pctText = formatChange(inTotal, after);
      L.pct.className = `pct ${pct > 0 ? 'save' : 'muted'}`;
      L.sizes.set(sizes ? `${sizes}  ` : '');
      L.pctRoll.set(pctText);
    }
    L.mainWidths = {
      title: this.measure.width(t1, lm.body.font),
      sizes: sizes ? this.measure.width(sizes, lm.meta.font) : 0,
      pct: this.measure.width(pctText, lm.meta.font),
      gap: lm.gapW,
    };
  }

  #fillFile(L, index, maxW, lm) {
    const s = this.session;
    const v = s.cells[index];
    const name = s.names[index];
    const key = `${index}|${v}|${name}|${s.outs[index]}|${Math.round(maxW)}|${this.t}|${this.fontsReady}`;
    if (key === L.hoverKey) return;
    L.hoverKey = key;
    if (name === undefined && this.names) this.names(index).then(() => this.invalidate(), () => {});
    const st = this.#status(index, null, 0);
    const t1 = this.measure.fit(name || `File ${formatCount(index + 1)}`, lm.body.font, maxW);
    L.a1.textContent = t1;
    L.a2s.textContent = st.sizes ? `${st.sizes}  ` : '';
    L.a2p.textContent = st.text;
    L.a2p.className = `pct ${st.tone}${st.text === '···' ? ' queued' : ''}`;
    L.altWidths = {
      title: this.measure.width(t1, lm.body.font),
      sizes: st.sizes ? this.measure.width(st.sizes, lm.meta.font) : 0,
      pct: this.measure.width(st.text, lm.meta.font),
      gap: lm.gapW,
    };
  }

  /** GROUPED band labels: L2 over two lines, L1 on one, else hidden; hover uses the band's slot. */
  #bandLabels(lm, hovered) {
    const s = this.session;
    const seen = new Set();
    const hoverBand = hovered >= 0 && this.inverse ? this.bands.find((b) => this.inverse[hovered] >= b.first && this.inverse[hovered] < b.first + b.count) : null;
    for (const b of this.bands) {
      const group = b.id === OTHER ? null : this.schema?.groupByIndex(b.id);
      const title = `${formatCount(b.count)} ${b.id === OTHER ? 'Other' : group ? group.name : 'Files'}`;
      const totals = b.id === OTHER ? b.members.reduce((acc, id) => {
        const t = s.groupTotals(id);
        return { inTotal: acc.inTotal + t.inTotal, after: acc.after + t.after, finished: acc.finished + t.finished };
      }, { inTotal: 0, after: 0, finished: 0 }) : s.groupTotals(b.id);
      const pctText = totals.finished === 0 ? '···' : formatChange(totals.inTotal, totals.after);
      const titleW = this.measure.width(title, lm.body.font);
      const pctW = this.measure.width(pctText, lm.meta.font);
      const e = this.#edges(b.rect.x, b.rect.y, b.rect.w, b.rect.h);
      const r = { x: b.rect.x + e.l, y: b.rect.y, w: b.rect.w - e.l - e.r, h: b.rect.h - e.b };
      const pair = { title: titleW, sizes: 0, pct: pctW, gap: lm.gapW };
      const widths = { title: titleW, pct: pctW, second: pctW, gap: lm.gapW };
      const form = bandLabelFormClear(r.w, r.h, widths, lm.B, lm.second, lm.body.cap, this.bandForms.get(b.id) ?? null, (f) =>
        this.#hitsZone(this.#pairInk(r, pair, f, false, false, lm)),
      );
      this.bandForms.set(b.id, form);
      // A file label in GROUPED uses its band's slot, whatever form the band label takes.
      const hovering = hoverBand === b && hovered >= 0;
      if (form >= BAND_FORMS && !hovering) continue;
      const key = b.id;
      seen.add(key);
      const L = this.bandLabels.get(key) || this.#makeLabel(key, b.id !== OTHER);
      this.#fillAggregate(L, title, totals, true, r.w - 2 * INSET, lm);
      L.mainForm = { form, short: false };
      this.#applyPairForm(L.main, r, L.mainForm, lm);
      const bottom = this.h - (r.y + r.h) + lm.metaBottom;
      const pos = `${r.x + INSET},${bottom}`;
      if (pos !== L.pos) {
        L.pos = pos;
        L.el.style.left = `${r.x + INSET}px`;
        L.el.style.bottom = `${bottom}px`;
      }
      if (hovering) {
        this.#fillFile(L, hovered, r.w - 2 * INSET, lm);
        this.#pairForm(L, 'alt', r, false, lm);
      }
      L.el.classList.toggle('hovering', hovering && this.hoverIndex >= 0);
      L.el.classList.toggle('alone', hovering && form >= BAND_FORMS);
      const dim = this.bandDims.get(b.id)?.current ?? 1;
      L.el.style.opacity = dim < 1 ? String(dim) : '';
    }
    for (const [key, L] of this.bandLabels) {
      if (!seen.has(key)) {
        L.el.remove();
        this.bandLabels.delete(key);
      }
    }
  }

  #selectionMarks() {
    const sel = this.selection;
    // One overlay follows the visible tile or folded square in either renderer. It leaves
    // the outer edge clear for selection and can extend past a very small mosaic square.
    const hover = this.fileRect(this.hoverIndex);
    const shade = this.hoverFrame;
    shade.hidden = !hover;
    if (hover) {
      const tiny = Math.min(hover.w, hover.h) < 12;
      const inset = tiny ? -1 : 2;
      shade.classList.toggle('tiny', tiny);
      shade.style.left = `${hover.x + inset}px`;
      shade.style.top = `${hover.y + inset}px`;
      shade.style.width = `${hover.w - 2 * inset}px`;
      shade.style.height = `${hover.h - 2 * inset}px`;
    }
    let frame = null;
    let underline = null;
    const d = this.dpr;
    if (sel && this.#mosaicView && this.order) {
      if (sel.type === 'file' && sel.index < this.session.count) {
        const p = this.inverse[sel.index];
        const band = this.bands.find((b) => p >= b.first && p < b.first + b.count);
        if (band) {
          const r = squareRect(band.grid, Math.floor((p - band.first) / band.grid.k));
          frame = { x: (band.x0 + r.x) / d, y: (band.y0 + r.y) / d, w: r.w / d, h: r.h / d };
        }
      } else if (sel.type === 'group') {
        const band = this.bands.find((b) => b.id === sel.group);
        if (band && this.bands.length > 1) underline = band.rect;
      }
    }
    if (frame) {
      const f = this.selFrame.style;
      const hair = hairlinePx(d) / d;
      f.left = `${frame.x - hair}px`;
      f.top = `${frame.y - hair}px`;
      f.width = `${frame.w + 2 * hair}px`;
      f.height = `${frame.h + 2 * hair}px`;
      f.borderWidth = `${hair}px`;
    }
    this.selFrame.classList.toggle('on', !!frame);
    this.selFrame.classList.toggle('focused', this.focused);
    if (underline) {
      const u = this.underline.style;
      const hair = hairlinePx(d) / d;
      u.left = `${underline.x}px`;
      u.width = `${underline.w}px`;
      u.top = `${underline.y + underline.h - hair}px`;
      u.height = `${hair}px`;
    }
    this.underline.classList.toggle('on', !!underline);
    // A filter's type match: the 1 px active-frontier rim around each lit band.
    const lit = this.highlight && this.#mosaicView ? this.bands.filter((b) => this.highlight.groups.has(b.id) || (b.id === OTHER && b.members.some((id) => this.highlight.groups.has(id)))) : [];
    const hair = hairlinePx(d) / d;
    lit.forEach((b, k) => {
      let f = this.hlFrames[k];
      if (!f) {
        f = document.createElement('div');
        f.className = 'hl-frame';
        this.selFrame.after(f);
        this.hlFrames.push(f);
      }
      const r = b.rect;
      f.style.left = `${r.x}px`;
      f.style.top = `${r.y}px`;
      f.style.width = `${r.w}px`;
      f.style.height = `${r.h}px`;
      f.style.borderWidth = `${hair}px`;
      f.classList.add('on');
    });
    for (let k = lit.length; k < this.hlFrames.length; k += 1) this.hlFrames[k].classList.remove('on');
  }

  /** Median and p95 of recent CPU-side frame submission times (ms), and frames produced. */
  frameStats() {
    const a = [...this.frameTimes].sort((x, y) => x - y);
    if (a.length === 0) return { frames: this.frames };
    return { median: a[a.length >> 1], p95: a[Math.floor(a.length * 0.95)], samples: a.length, frames: this.frames };
  }
}
