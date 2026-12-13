// Text that lives over the canvas. Numbers roll digit by digit: changed glyphs
// slide 6 px with a 140 ms cross-fade, unchanged ones stay still. Mono text has fixed advances,
// so widths never jitter.

import { ROLL_MS, REDUCED_FADE } from './motion.js';
import { truncateMiddle } from './format.js';
import { textSize } from './layout.js';

const EASE = 'cubic-bezier(0.22, 1, 0.36, 1)'; // ease-out quint

/** A span whose text rolls when it changes. */
export class Roll {
  constructor(el, motion) {
    this.el = el;
    this.text = '';
    this.motion = motion; // () => boolean, false with reduced motion
    this.changedAt = -Infinity;
  }

  set(text, roll = true) {
    if (text === this.text) return;
    const prev = this.text;
    this.text = text;
    const el = this.el;
    const now = performance.now();
    // A number that changes faster than the roll itself (live progress) just swaps glyphs.
    const settled = now - this.changedAt > ROLL_MS * 2;
    this.changedAt = now;
    if (!roll || !settled || !prev || prev.length !== text.length || !el.isConnected) {
      el.textContent = text;
      el.dataset.chars = '';
      return;
    }
    if (el.dataset.chars !== '1') {
      el.textContent = '';
      for (const ch of prev) {
        const s = document.createElement('span');
        s.className = 'ch';
        s.textContent = ch;
        el.append(s);
      }
      el.dataset.chars = '1';
    }
    const spans = el.children;
    const motion = this.motion();
    for (let i = 0; i < text.length; i += 1) {
      const span = spans[i];
      if (!span || span.firstChild?.nodeValue === text[i]) continue;
      const old = span.firstChild?.nodeValue || '';
      span.textContent = text[i];
      if (!motion) {
        span.animate([{ opacity: 0 }, { opacity: 1 }], { duration: REDUCED_FADE, easing: 'linear' });
        continue;
      }
      span.animate(
        [
          { transform: 'translateY(6px)', opacity: 0 },
          { transform: 'translateY(0)', opacity: 1 },
        ],
        { duration: ROLL_MS, easing: EASE },
      );
      if (old.trim()) {
        const ghost = document.createElement('span');
        ghost.className = 'ghost';
        ghost.textContent = old;
        span.append(ghost);
        ghost
          .animate(
            [
              { transform: 'translateY(0)', opacity: 1 },
              { transform: 'translateY(-6px)', opacity: 0 },
            ],
            { duration: ROLL_MS, easing: EASE, fill: 'forwards' },
          )
          .finished.then(
            () => ghost.remove(),
            () => ghost.remove(),
          );
      }
    }
  }
}

/** Text measurement with the page's own fonts (canvas measureText is cheap and exact). */
export class Measure {
  constructor() {
    this.ctx = document.createElement('canvas').getContext('2d');
    this.cache = new Map();
  }

  width(text, font) {
    const key = `${font}|${text}`;
    let w = this.cache.get(key);
    if (w === undefined) {
      this.ctx.font = font;
      w = this.ctx.measureText(text).width;
      if (this.cache.size > 4000) this.cache.clear();
      this.cache.set(key, w);
    }
    return w;
  }

  /**
   * How far right of its advance-centred place `text` moves so its ink centres instead: the
   * outer side bearings differ, which put an advance-centred "Lighter" 4.5 px left of the axis at
   * 44 px.
   */
  inkShift(text, font) {
    const key = `${font}|ink|${text}`;
    let d = this.cache.get(key);
    if (d === undefined) {
      this.ctx.font = font;
      const m = this.ctx.measureText(text);
      d = m.width / 2 - (m.actualBoundingBoxRight - m.actualBoundingBoxLeft) / 2;
      if (this.cache.size > 4000) this.cache.clear();
      this.cache.set(key, d);
    }
    return d;
  }

  /** `text` middle-truncated with `…` to fit `max` px. */
  fit(text, font, max) {
    return truncateMiddle(text, max, (s) => this.width(s, font));
  }

  /**
   * Font metrics for placing text by its baseline: `top` is the baseline's distance from the top
   * of a `lineBox` px CSS line box, `cap` the cap height.
   */
  metrics(font, lineBox) {
    const key = `${font}|metrics|${lineBox}`;
    let m = this.cache.get(key);
    if (m === undefined) {
      this.ctx.font = font;
      const t = this.ctx.measureText('H');
      const ascent = t.fontBoundingBoxAscent ?? t.actualBoundingBoxAscent;
      const descent = t.fontBoundingBoxDescent ?? t.actualBoundingBoxDescent;
      m = { top: (lineBox - ascent - descent) / 2 + ascent, cap: t.actualBoundingBoxAscent, ascent, descent };
      this.cache.set(key, m);
    }
    return m;
  }

  clear() {
    this.cache.clear();
  }
}

const SANS = 'Inter, system-ui, sans-serif';
const MONO = '"JetBrains Mono", ui-monospace, monospace';

/** Body (Inter 15), meta (mono 14) and title (Inter 600) fonts at text scale `t`. */
export const bodyFont = (t) => `400 ${textSize(15, t)}px ${SANS}`;
export const metaFont = (t) => `400 ${textSize(14, t)}px ${MONO}`;
export const titleFont = (size) => `600 ${size}px ${SANS}`;
