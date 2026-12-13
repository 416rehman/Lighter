// Compartment reflow: the rung ladder R0-R6, the row split, global tabs and
// the compartment heights. Pure functions over measured widths (px at the active text scale), so
// the choice is testable and the DOM only renders what was decided. They mirror
// `lighter_ui::layout::compartment` operation for operation; the shared fixtures pin both.

import { lineBox, textSize } from './layout.js';

export const R0 = 0;
export const R1 = 1;
export const R2 = 2;
export const R3 = 3;
export const R4 = 4;
export const R5 = 5;
export const R6 = 6;

export const GAP_WIDE = 45;
export const GAP = 30;
export const TAB_GAP = 20;
/** A roomier rung (or tab form) returns only with this much to spare. */
export const SPARE = 8;
/** Keep the reference layout width on large screens. */
export const MEASURE = 880;

/** Global tab forms, roomiest first: beside the title, on their own line, paged with `+N`. */
export const TABS_BESIDE = 0;
export const TABS_OWN_LINE = 1;
export const TABS_PAGED = 2;

const RUNGS = [R0, R1, R2, R3, R4, R5, R6];

/** Column gap of a rung. */
export function rungGap(rung) {
  return rung === R0 ? GAP_WIDE : GAP;
}

/** The header (and `Apply`) share the param row: R0-R2 outside the global scope. */
function headerInRow(scope, rung) {
  return scope.scope !== 'global' && rung < R3;
}

/**
 * Use the larger of the label and value widths. For expanded choices,
 * measure the entire row of options. The narrowest layout limits the
 * width of long labels and values but keeps expanded options intact.
 */
function column(p, strip, cap) {
  const label = Math.min(p.label, cap);
  return strip && p.strip != null ? Math.max(label, p.strip) : Math.max(label, Math.min(p.value, cap));
}

/** `Σ cols` left to right plus `gap` between columns. */
function colsWidth(cols, gap) {
  if (cols.length === 0) return 0;
  let sum = 0;
  for (const c of cols) sum += c;
  return sum + gap * (cols.length - 1);
}

/** One row of `cols` at `gap`, with the header before it and `Apply` after it when they share it. */
function rowWidth(scope, cols, gap, header) {
  let sum = 0;
  let items = 0;
  if (header) {
    sum += scope.header;
    items += 1;
  }
  for (const c of cols) {
    sum += c;
    items += 1;
  }
  if (header && scope.apply != null) {
    sum += scope.apply;
    items += 1;
  }
  return items === 0 ? 0 : sum + gap * (items - 1);
}

/** Fewest ordered rows of `cols` within `wc` (greedy), or null when one column alone is wider. */
function fewestRows(cols, gap, wc) {
  let rows = 1;
  let run = null;
  for (const c of cols) {
    if (c > wc) return null;
    if (run === null) run = c;
    else if (run + gap + c <= wc) run = run + gap + c;
    else {
      rows += 1;
      run = c;
    }
  }
  return rows;
}

/** Every split of `0..n` into `rows` non-empty runs, as the end of each run, shortest first row first. */
function* splits(n, rows, start = 0) {
  if (rows === 1) {
    yield [n];
    return;
  }
  for (let end = start + 1; end <= n - (rows - 1); end += 1) {
    for (const rest of splits(n, rows - 1, end)) yield [end, ...rest];
  }
}

/**
 * R5 (`cap` infinite) and R6 (`cap = wc`): params in order, split into the fewest rows that fit
 * `wc` with every enum cycling; within each row the budgeted strips return in order wherever the
 * row still fits with them. Of the splits, the one keeping the most strips, then the narrowest
 * widest row; ties go to the split whose earlier rows are fuller (as text wraps). Null when one
 * column alone is wider than `wc` (or there are no params).
 */
function splitRows(params, wc, cap) {
  const n = params.length;
  if (n === 0) return null;
  const cycles = params.map((p) => column(p, false, cap));
  const count = fewestRows(cycles, GAP, wc);
  if (count === null || count > n) return null;
  let best = null;
  for (const cuts of splits(n, count)) {
    const rows = [];
    const strips = params.map(() => false);
    let kept = 0;
    let widest = 0;
    let start = 0;
    let fits = true;
    for (const end of cuts) {
      let cols = cycles.slice(start, end);
      if (colsWidth(cols, GAP) > wc) {
        fits = false;
        break;
      }
      for (let i = start; i < end; i += 1) {
        if (params[i].strip == null) continue;
        const trial = cols.slice();
        trial[i - start] = column(params[i], true, cap);
        if (colsWidth(trial, GAP) <= wc) {
          cols = trial;
          strips[i] = true;
          kept += 1;
        }
      }
      widest = Math.max(widest, colsWidth(cols, GAP));
      rows.push({ from: start, to: end });
      start = end;
    }
    if (!fits) continue;
    if (!best || kept > best.kept || (kept === best.kept && widest <= best.widest + 1e-9)) best = { rows, strips, kept, widest };
  }
  return best;
}

/**
 * The first rung whose rows all fit `wc = W − 40`; a less compressed rung than `current`
 * needs 8 px to spare. `scope`: `{ scope: 'session' | 'file' | 'filter' | 'global', header,
 * apply, params: [{ label, value, strip }] }` where `header` is the title line (title + 20 +
 * Reset/Inherit, + 20 + Download), `apply` the `Apply · {n} files` width or null, `value` an
 * enum's widest option and `strip` the width of all visible options
 * (else null). The global scope skips R3 and R4: its header always has a line of its own.
 * Returns `{ rung, rows: [{ from, to }], strips, columns, gap, width, measure, headerLine }`.
 */
export function chooseRung(scope, wc, current = null) {
  const params = scope.params;
  const n = params.length;
  const budget = params.map((p) => p.strip != null);
  const natural = rowWidth(
    scope,
    params.map((p, i) => column(p, budget[i], Infinity)),
    GAP_WIDE,
    headerInRow(scope, R0),
  );
  const measure = Math.min(wc, Math.max(MEASURE, natural));
  const done = (rung, rows, strips, columns, width) => ({
    rung,
    rows,
    strips,
    columns,
    gap: rungGap(rung),
    width,
    measure,
    headerLine: !headerInRow(scope, rung),
  });
  const split = (rung, sp, cap) =>
    done(
      rung,
      n === 0 ? [{ from: 0, to: 0 }] : sp.rows,
      sp.strips,
      params.map((p, i) => column(p, sp.strips[i], cap)),
      sp.widest,
    );
  for (const rung of RUNGS) {
    if (scope.scope === 'global' && (rung === R3 || rung === R4)) continue;
    const spare = current !== null && current !== undefined && rung < current ? SPARE : 0;
    if (rung === R5) {
      const sp = splitRows(params, wc, Infinity);
      if (sp && sp.widest + spare <= wc) return split(rung, sp, Infinity);
    } else if (rung === R6) {
      const room = Math.max(0, wc);
      const sp = splitRows(params, room, room) ?? {
        rows: params.map((_, i) => ({ from: i, to: i + 1 })),
        strips: params.map(() => false),
        kept: 0,
        widest: room,
      };
      return split(rung, sp, room);
    } else {
      const keepStrips = rung === R0 || rung === R1 || rung === R3;
      const strips = budget.map((b) => b && keepStrips);
      const columns = params.map((p, i) => column(p, strips[i], Infinity));
      const width = rowWidth(scope, columns, rungGap(rung), headerInRow(scope, rung));
      if (width + spare <= wc) return done(rung, [{ from: 0, to: n }], strips, columns, width);
    }
  }
  throw new Error('R6 always lays out');
}

/**
 * Global tabs: beside the header (`header + 45 + tabs ≤ wc`), else on a line of their
 * own, else paged: the run of neighbouring tabs that holds the active one (growing right first,
 * then left) within `wc − 20 − more`, then `+N`. `tabs` are the tab widths and `more` the width
 * of the `+N` reference. A roomier form than `current` returns only with 8 px to spare.
 * Returns `{ form, shown: [indices], hidden }`.
 */
export function chooseTabs({ wc, header, tabs, active, more }, current = null) {
  if (tabs.length === 0) return { form: TABS_BESIDE, shown: [], hidden: 0 };
  const total = colsWidth(tabs, TAB_GAP);
  const spare = (form) => (current !== null && current !== undefined && form < current ? SPARE : 0);
  const all = tabs.map((_, i) => i);
  if (header + GAP_WIDE + total + spare(TABS_BESIDE) <= wc) return { form: TABS_BESIDE, shown: all, hidden: 0 };
  if (total + spare(TABS_OWN_LINE) <= wc) return { form: TABS_OWN_LINE, shown: all, hidden: 0 };
  const room = wc - TAB_GAP - more;
  const at = Math.min(Math.max(0, active), tabs.length - 1);
  let from = at;
  let to = at + 1;
  let w = tabs[at];
  for (;;) {
    if (to < tabs.length && w + TAB_GAP + tabs[to] <= room) {
      w += TAB_GAP + tabs[to];
      to += 1;
    } else if (from > 0 && w + TAB_GAP + tabs[from - 1] <= room) {
      from -= 1;
      w += TAB_GAP + tabs[from];
    } else break;
  }
  return { form: TABS_PAGED, shown: all.slice(from, to), hidden: tabs.length - (to - from) };
}

/** Line-box growth at text scale `t` over t = 1: (label 11 → 14, value 16 → 20). */
function growth(t) {
  return [lineBox(textSize(11, t)) - 14, lineBox(textSize(16, t)) - 20];
}

/**
 * Height of a session or file compartment: `84 + 34·[header on its own line] + 63·(rows − 1)` at
 * t = 1; the header line grows by the label line box, each row by label + value.
 */
export function sessionHeight(t, headerOwnLine, rows) {
  const [dl, dv] = growth(t);
  const row = dl + dv;
  return 84 + row + (headerOwnLine ? 34 + dl : 0) + (Math.max(1, rows) - 1) * (63 + row);
}

/** Height of the global compartment: `145 + 29·[tabs on their own line] + 63·(rows − 1)` at t = 1. */
export function globalHeight(t, tabsOwnLine, rows) {
  const [dl, dv] = growth(t);
  const row = dl + dv;
  return 145 + dl + row + (tabsOwnLine ? 29 + dl : 0) + (Math.max(1, rows) - 1) * (63 + row);
}

/** Add 45 px to the session height, or to 39 px for a single row. */
export function filterHeight(t, oneLine, session) {
  const [, dv] = growth(t);
  return 45 + dv + (oneLine ? 39 + dv : session);
}

/** Height of a rung layout at text scale `t` (global: `tabsOwnLine` adds the tabs line). */
export function rungHeight(plan, scope, t, tabsOwnLine = false) {
  const rows = Math.max(1, plan.rows.length);
  return scope === 'global' ? globalHeight(t, tabsOwnLine, rows) : sessionHeight(t, plan.rung >= R3, rows);
}
