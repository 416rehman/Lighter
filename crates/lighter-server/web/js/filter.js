// Filter row: files by type for the chips, the chip page that fits, the
// placeholder, and fuzzy filename matching. No DOM; the compartment measures and draws.

import { formatCount, formatCountShort, ELLIPSIS } from './format.js';

/** Chips show the top five types by count; the rest page behind `+N`. */
export const CHIPS_PER_PAGE = 5;
export const CHIP_GAP = 20;
/** Below this input width the placeholder shortens to `Filter…`. */
export const PLACEHOLDER_MIN = 160;
/** Filename matches kept per query (↑/↓ cycle through them). */
export const MATCH_LIMIT = 200;

/**
 * Files per type: `[{ id, name, group, count }]`, most first, then by name. Files whose name or
 * type the page does not know yet are left out.
 */
export function typeCounts(names, count, schema) {
  const byId = new Map();
  for (let i = 0; i < count; i += 1) {
    const name = names[i];
    if (!name) continue;
    const codec = schema.codecForName(name);
    if (!codec) continue;
    const t = byId.get(codec.id);
    if (t) t.count += 1;
    else byId.set(codec.id, { id: codec.id, name: codec.name, group: codec.group, extensions: codec.extensions, count: 1 });
  }
  return [...byId.values()].sort((a, b) => b.count - a.count || a.name.localeCompare(b.name));
}

/** `PNG 4.2k`. */
export function chipText(type) {
  return `${type.name} ${formatCountShort(type.count)}`;
}

/** Types whose name or an extension contains `query` (case-insensitive); all when it is empty. */
export function matchTypes(types, query) {
  const q = query.trim().toLowerCase().replace(/^\./, '');
  if (!q) return types;
  return types.filter((t) => t.name.toLowerCase().includes(q) || (t.extensions || []).some((e) => e.includes(q)));
}

/**
 * Show up to five types that fit the available width. Keep the selected type
 * first and sort the rest by count. The +N button counts hidden types. The width function measures
 * a chip, `more(n)` the `+N` button. Returns `{ shown, hidden, next }` (`next`: the page `+N`
 * turns to, wrapping to 0).
 */
export function chipRow(types, { selected = null, page = 0, room, width, more }) {
  const sel = selected ? (types.find((t) => t.id === selected) ?? null) : null;
  const rest = sel ? types.filter((t) => t !== sel) : types;
  const cap = CHIPS_PER_PAGE - (sel ? 1 : 0);
  const pages = [];
  let at = 0;
  do {
    const shown = [];
    let used = sel ? width(sel) : 0;
    while (at < rest.length && shown.length < cap) {
      const add = (used > 0 ? CHIP_GAP : 0) + width(rest[at]);
      const hiddenAfter = types.length - (sel ? 1 : 0) - shown.length - 1;
      const reserve = hiddenAfter > 0 ? CHIP_GAP + more(hiddenAfter) : 0;
      if (used + add + reserve > room) break;
      shown.push(rest[at]);
      used += add;
      at += 1;
    }
    if (shown.length === 0) {
      if (pages.length === 0) pages.push(shown);
      break;
    }
    pages.push(shown);
  } while (at < rest.length);
  const p = Math.min(Math.max(0, page), pages.length - 1);
  const shown = sel ? [sel, ...pages[p]] : pages[p];
  return { shown, hidden: types.length - shown.length, next: p + 1 < pages.length ? p + 1 : 0 };
}

/** `Filter 12 types or 4,210 files…`, or `Filter…` when the input is narrower than 160 px. */
export function placeholder(types, files, inputWidth) {
  if (inputWidth < PLACEHOLDER_MIN) return `Filter${ELLIPSIS}`;
  return `Filter ${formatCount(types)} ${types === 1 ? 'type' : 'types'} or ${formatCount(files)} ${files === 1 ? 'file' : 'files'}${ELLIPSIS}`;
}

const isBoundary = (c) => c === '/' || c === '\\' || c === '_' || c === '-' || c === '.' || c === ' ';

/**
 * Fuzzy, case-insensitive score of `query` against `text`: its characters in order, -1 when they
 * are not all there. Runs, word starts and an early first hit score higher.
 */
export function fuzzyScore(query, text) {
  const q = query.toLowerCase();
  if (q.length === 0) return 0;
  const t = text.toLowerCase();
  const direct = t.indexOf(q);
  if (direct >= 0) {
    // A contiguous hit beats any scattered one; at a word start or the start more so.
    const start = direct === 0 || isBoundary(t[direct - 1]) ? 2 : 1;
    return 1000 + 100 * start - Math.min(99, direct);
  }
  let score = 0;
  let run = 0;
  let ti = 0;
  let first = -1;
  for (let qi = 0; qi < q.length; qi += 1) {
    const c = q[qi];
    let found = -1;
    for (; ti < t.length; ti += 1) {
      if (t[ti] === c) {
        found = ti;
        break;
      }
    }
    if (found < 0) return -1;
    if (first < 0) first = found;
    run = qi > 0 && found === ti && t[found - 1] === q[qi - 1] ? run + 1 : 0;
    score += 10 + 5 * run + (found === 0 || isBoundary(t[found - 1]) ? 8 : 0);
    ti = found + 1;
  }
  return score - Math.min(20, first);
}

/** The best filename matches: `[{ index, score }]`, best first, at most `limit`. */
export function matchFiles(query, names, count, limit = MATCH_LIMIT) {
  const q = query.trim();
  if (!q) return [];
  const out = [];
  let floor = -1;
  for (let i = 0; i < count; i += 1) {
    const name = names[i];
    if (!name) continue;
    const score = fuzzyScore(q, name);
    if (score < 0 || (out.length >= limit && score <= floor)) continue;
    out.push({ index: i, score });
    if (out.length > limit * 2) {
      out.sort(byScore);
      out.length = limit;
      floor = out[out.length - 1].score;
    }
  }
  out.sort(byScore);
  if (out.length > limit) out.length = limit;
  return out;
}

function byScore(a, b) {
  return b.score - a.score || a.index - b.index;
}
