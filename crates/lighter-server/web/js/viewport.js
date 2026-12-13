// Floating vs Page mode and the slab's size in the page. Pure functions of
// the viewport, so the decisions are testable; app.js applies them on every resize.

import { lineBox, textSize } from './layout.js';

export const FLOATING = 'floating';
export const PAGE = 'page';

/** Page mode below this viewport (CSS px) even with a fine pointer. */
export const PAGE_BELOW_W = 600;
export const PAGE_BELOW_H = 400;
/** Floating margin around the slab. */
export const MARGIN = 20;
export const SLAB_MIN_H = 200;
/** The bottom sheet never covers more than this share of the visual viewport. */
export const SHEET_SHARE = 0.6;
/** Settled chrome line (dot and gear centres) below the slab's top edge. */
export const CHROME_LINE = 26;

/**
 * Page mode on touch-first devices (`(hover: none) and (pointer: coarse)`) and on viewports
 * under 600 × 400; Floating otherwise.
 */
export function viewMode(vw, vh, coarse) {
  return coarse || vw < PAGE_BELOW_W || vh < PAGE_BELOW_H ? PAGE : FLOATING;
}

/**
 * Floating slab (logical px): `w = min(920, vw − 40)`, `h = clamp(round(w·336/920), 200,
 * vh − 40 − H_c)`; `+` (zoomed) fills `(vw − 40) × (vh − 40 − H_c)`. The 200 floor wins when
 * the viewport is shorter; the compartment then pages its rows.
 */
export function floatingSlab(vw, vh, compartment = 0, zoomed = false) {
  const w = Math.max(1, zoomed ? vw - 2 * MARGIN : Math.min(920, vw - 2 * MARGIN));
  const room = vh - 2 * MARGIN - compartment;
  const natural = zoomed ? room : Math.round((w * 336) / 920);
  return { w, h: Math.max(SLAB_MIN_H, Math.min(natural, room)) };
}

/** Floating slab top: centred, moving up only when the compartment would leave the page. */
export function floatingTop(vh, h, compartment) {
  let top = Math.max(MARGIN, (vh - h) / 2);
  if (top + h + compartment + MARGIN > vh) top = Math.max(MARGIN, vh - MARGIN - h - compartment);
  return Math.round(top);
}

/** Room for the Floating compartment under a slab of height `h` (rows page beyond it). */
export function floatingCompartmentRoom(vh, h) {
  return Math.max(0, vh - 2 * MARGIN - h);
}

/**
 * Slab floor while a compartment is inset: `F = max(120, 52 + 2·lb_body)`, lb_body the
 * body line box `round(1.25 × body)`.
 */
export function slabFloor(t) {
  return Math.max(120, 52 + 2 * lineBox(textSize(15, t)));
}

/**
 * Page-mode bottom sheet room: at most 60 % of the visual viewport, and never shrinking the slab
 * below its floor (down to the 32 px strip when even the header and one row would not fit).
 */
export function pageSheetRoom(vh, visualH, t, needed = 0) {
  const share = Math.floor(SHEET_SHARE * visualH);
  const floor = Math.min(vh, slabFloor(t));
  const room = Math.min(share, vh - floor);
  return needed > room ? Math.min(share, Math.max(room, Math.min(needed, vh - 32))) : room;
}

/** Text and controls stay inside `max(20, env(safe-area-inset-*) + 9)` per edge. */
export function safeInsets(env) {
  const inset = (v) => Math.max(MARGIN, (v || 0) + 9);
  return { top: inset(env.top), right: inset(env.right), bottom: inset(env.bottom), left: inset(env.left) };
}

/**
 * Chrome placement in slab-local px. Floating: dots at (20, 20), centres y 26, gear centre
 * (W − 27, 26). Page: the × dot and the gear sit on the chrome line `safe-top + 26`, inside the
 * safe insets.
 */
export function chromePlacement(mode, w, env = {}) {
  if (mode !== PAGE) return { line: CHROME_LINE, left: MARGIN, gear: w - 27 };
  const safe = safeInsets(env);
  return { line: (env.top || 0) + CHROME_LINE, left: safe.left, gear: w - safe.right - 7 };
}
