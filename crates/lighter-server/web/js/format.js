// Byte, percent and count formatting. Mirrors lighter_plugin_sdk::bytesize so every surface
// prints identical strings: SI decimal units, one decimal on measured sizes,
// U+2192 between sizes, U+2212 on savings.

const UNITS = ['B', 'KB', 'MB', 'GB', 'TB'];
export const ARROW = '→';
export const MINUS = '−';
export const DOT = '·';
export const ELLIPSIS = '…';

// Rust formats `{:.1}` from the exact binary value and breaks exact ties to even; toFixed breaks
// them upwards. Exact ties are the only place the two differ.
function fixed1(value) {
  const twenty = value * 20;
  if (Number.isInteger(twenty) && Math.abs(twenty % 2) === 1) {
    const down = Math.floor(value * 10);
    const tenths = down % 2 === 0 ? down : down + 1;
    return (tenths / 10).toFixed(1);
  }
  return value.toFixed(1);
}

function scaled(bytes) {
  let value = bytes;
  let unit = 0;
  while (value >= 1000 && unit < UNITS.length - 1) {
    value /= 1000;
    unit += 1;
  }
  // 999.96 KB would print as "1000.0 KB"; promote instead.
  if (unit < UNITS.length - 1 && Math.round(value * 10) >= 10000) {
    value /= 1000;
    unit += 1;
  }
  return [value, UNITS[unit]];
}

/** Measured sizes: `18.4 MB`, `42.0 MB`, `412.6 GB`; bytes stay integral (`512 B`). */
export function formatBytes(bytes) {
  const n = Math.max(0, Math.round(bytes));
  const [value, unit] = scaled(n);
  return unit === 'B' ? `${n} B` : `${fixed1(value)} ${unit}`;
}

/** Values the user typed: a trailing `.0` is dropped (`2 MB`, `1.5 MB`). */
export function formatBytesCompact(bytes) {
  const n = Math.max(0, Math.round(bytes));
  const [value, unit] = scaled(n);
  if (unit === 'B') return `${n} B`;
  const s = fixed1(value);
  return `${s.endsWith('.0') ? s.slice(0, -2) : s} ${unit}`;
}

/** `18.4 MB → 2.1 MB`. */
export function formatTransition(before, after) {
  return `${formatBytes(before)} ${ARROW} ${formatBytes(after)}`;
}

/** Whole-percent savings, never negative (`88` for 18.4 MB → 2.1 MB). */
export function savingsPercent(before, after) {
  if (!(before > 0) || !(after < before)) return 0;
  const saved = ((before - after) / before) * 100;
  return Math.min(100, Math.max(0, Math.round(saved)));
}

/** `−88%`, or `0%` when nothing was saved. */
export function formatSavings(before, after) {
  return formatPercent(savingsPercent(before, after));
}

/** Savings already reduced to a whole percent (cell payload). */
export function formatPercent(pct) {
  return pct > 0 ? `${MINUS}${pct}%` : '0%';
}

/** A resize, crop or trim may be larger than the input. */
export function formatChange(before, after) {
  if (before > 0 && after > before) return `+${Math.round((after - before) / before * 100)}%`;
  return formatSavings(before, after);
}

/** Chips and compact counts: `920`, `4.2k`, `12k`, `1.2M`. */
export function formatCountShort(n) {
  if (n < 1000) return String(n);
  if (n < 10000) return trimPoint(`${fixed1(n / 1e3)}k`);
  if (n < 1000000) return `${Math.floor(n / 1000)}k`;
  return trimPoint(`${fixed1(n / 1e6)}M`);
}

function trimPoint(s) {
  return s.replace('.0k', 'k').replace('.0M', 'M');
}

/** Grouped thousands: `1,000,000`. */
export function formatCount(n) {
  const digits = String(Math.max(0, Math.trunc(n)));
  let out = '';
  for (let i = 0; i < digits.length; i += 1) {
    if (i > 0 && (digits.length - i) % 3 === 0) out += ',';
    out += digits[i];
  }
  return out;
}

/** `1 file`, `24 files`, `1,000,000 files`. */
export function formatFiles(n) {
  return `${formatCount(n)} ${n === 1 ? 'file' : 'files'}`;
}

/**
 * Parse `500k`, `2MB`, `1.5 MiB`, `1000`, `off`. Decimal units unless the unit carries an `i`.
 * Returns `null` for off/empty, a byte count, or throws RangeError for anything else.
 */
export function parseBytes(input) {
  const s = String(input).trim().toLowerCase();
  if (s === '' || s === 'off' || s === 'none' || s === '—' || s === '-') return null;
  const m = /^([0-9_]*\.?[0-9_]*)\s*([a-z]*)$/.exec(s);
  if (!m || m[1].replace(/_/g, '') === '' || m[1] === '.') throw new RangeError(`invalid size ${input}`);
  const value = Number(m[1].replace(/_/g, ''));
  const mult = {
    '': 1,
    b: 1,
    k: 1e3,
    kb: 1e3,
    m: 1e6,
    mb: 1e6,
    g: 1e9,
    gb: 1e9,
    t: 1e12,
    tb: 1e12,
    ki: 1024,
    kib: 1024,
    mi: 1024 ** 2,
    mib: 1024 ** 2,
    gi: 1024 ** 3,
    gib: 1024 ** 3,
    ti: 1024 ** 4,
    tib: 1024 ** 4,
  }[m[2]];
  if (mult === undefined || !Number.isFinite(value)) throw new RangeError(`invalid size ${input}`);
  const bytes = Math.round(value * mult);
  if (!Number.isSafeInteger(bytes) || bytes < 0) throw new RangeError(`invalid size ${input}`);
  return bytes === 0 ? null : bytes;
}

// 1-2-5 ladder for scrubbing byte sizes: 10 KB … 50 GB.
const LADDER = [];
for (let decade = 1e4; decade <= 1e10; decade *= 10) {
  LADDER.push(decade, decade * 2, decade * 5);
}

/** Step a byte size along the 1-2-5 ladder; stepping below the first rung turns it off. */
export function stepBytes(bytes, steps) {
  if (steps === 0) return bytes;
  let i;
  if (bytes === null) {
    if (steps < 0) return null;
    i = LADDER.indexOf(1e6) - 1;
  } else {
    // Snap to the nearest rung at or below the value, so 1.5 MB steps to 2 MB / 1 MB.
    i = LADDER.findLastIndex((v) => v <= bytes);
    if (i >= 0 && LADDER[i] !== bytes && steps < 0) i += 1;
  }
  const next = i + steps;
  if (next < 0) return null;
  return LADDER[Math.min(next, LADDER.length - 1)];
}

/**
 * The middle truncation of `text` keeping `keep` characters (code points) plus `…`: the tail
 * keeps the extension and two characters before it, or 2/5 of `keep` when that is more
 * (`studio_hero_final.png`, 10 → `stud…al.png`). Text of at most `keep` characters is returned
 * whole. Matches `truncate_middle_chars` in lighter-ui.
 */
export function truncateMiddleChars(text, keep) {
  const chars = Array.from(text);
  if (keep >= chars.length) return text;
  return cutMiddle(chars, extensionLength(text), keep);
}

/**
 * `text` middle-truncated with `…` to the most characters whose `measure` fits `maxWidth`,
 * keeping the tail (and so the extension) visible; `…` alone, then '' when even that does not
 * fit. Matches `truncate_middle` in lighter-ui.
 */
export function truncateMiddle(text, maxWidth, measure) {
  if (measure(text) <= maxWidth) return text;
  const chars = Array.from(text);
  const ext = extensionLength(text);
  let lo = 0;
  let hi = Math.max(0, chars.length - 1);
  while (lo < hi) {
    const mid = Math.ceil((lo + hi) / 2);
    if (measure(cutMiddle(chars, ext, mid)) <= maxWidth) lo = mid;
    else hi = mid - 1;
  }
  if (lo === 0 && measure(ELLIPSIS) > maxWidth) return '';
  return cutMiddle(chars, ext, lo);
}

/** Characters from the last `.` to the end (0 without one). */
function extensionLength(text) {
  const dot = text.lastIndexOf('.');
  return dot < 0 ? 0 : Array.from(text.slice(dot)).length;
}

function cutMiddle(chars, ext, keep) {
  const tail = Math.min(keep, Math.max(ext + 2, Math.floor((keep * 2) / 5)));
  return `${chars.slice(0, keep - tail).join('')}${ELLIPSIS}${tail > 0 ? chars.slice(chars.length - tail).join('') : ''}`;
}
