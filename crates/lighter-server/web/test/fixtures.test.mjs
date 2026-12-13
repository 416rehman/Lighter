// Parity with the desktop: `crates/lighter-ui/tests/layout_tables.rs` exports what the Rust layout
// computes to `crates/lighter-ui/tests/fixtures/layout_fixtures.json`, and this suite asserts that
// the mirror computes the same, bit for bit. The file is required: a missing or stale export fails
// here. Logical px unless a key ends in `_px`; orientation `landscape` | `portrait`; order
// `column-major` | `row-major`; band group −1 is Other. Label, title, truncation and rung cases
// inject measured widths, so the decision logic is compared without font shaping.

import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

import {
  resolveLayout,
  layoutMemory,
  gridSpec,
  rowLength,
  tileRects,
  hitTile,
  neighbor,
  mosaicGrid,
  hitSquare,
  squareRect,
  bandLayout,
  fieldRadii,
  titleWindowSize,
  titlePx,
  titleBaselines,
  halftonePitch,
  textSize,
  lineBox,
  hairlinePx,
  labelBaseline,
  secondLine,
  labelBlockHeights,
  fullLabelForm,
  fullLabelFormClear,
  percentLabelsFit,
  bandLabelForm,
  bandLabelFormClear,
  slotForm,
  chromeZones,
  COL_MAJOR,
  ROW_MAJOR,
  LANDSCAPE,
} from '../js/layout.js';
import { previewEdgeFor } from '../js/preview.js';
import { truncateMiddle, truncateMiddleChars } from '../js/format.js';
import { chooseRung, chooseTabs, sessionHeight, globalHeight, filterHeight } from '../js/rungs.js';
import { slabFloor } from '../js/viewport.js';

const PATH = fileURLToPath(new URL('../../../lighter-ui/tests/fixtures/layout_fixtures.json', import.meta.url));
const doc = JSON.parse(readFileSync(PATH, 'utf8'));

const rowsOf = (a) => (a.compact || !a.spec ? null : Array.from({ length: a.spec.rows }, (_, r) => rowLength(a.spec, r)));
const orderOf = (name) => (name === 'row-major' ? ROW_MAJOR : COL_MAJOR);
const nonEmpty = (list, name) => {
  assert.ok(Array.isArray(list) && list.length > 0, `fixture section ${name} is missing or empty`);
  return list;
};

test('the fixture file is the one this suite reads', () => {
  assert.equal(doc.schema.version, 1);
  assert.equal(doc.schema.generated_by, 'crates/lighter-ui/tests/layout_tables.rs');
});

test('grids match the desktop solver', () => {
  for (const g of nonEmpty(doc.grids, 'grids')) {
    const a = resolveLayout(g.n, g.w, g.h, layoutMemory());
    const label = `N=${g.n} ${g.w}×${g.h}`;
    assert.equal(a.orientation, g.orientation, label);
    assert.equal(a.compact === true, g.compact === true, label);
    if (!g.compact) assert.deepEqual(rowsOf(a), g.rows, label);
  }
});

test('remembered rows and orientation follow the same path', () => {
  for (const seq of nonEmpty(doc.sequences, 'sequences')) {
    const memory = layoutMemory();
    seq.steps.forEach((step, i) => {
      const a = resolveLayout(seq.n, step.w, step.h, memory);
      const label = `N=${seq.n} step ${i} ${step.w}×${step.h}`;
      assert.equal(a.orientation, step.orientation, label);
      assert.deepEqual(rowsOf(a), step.rows, label);
    });
  }
});

test('px-step resize walks cross the feasibility and compact edges identically', () => {
  for (const walk of nonEmpty(doc.walks, 'walks')) {
    const memory = layoutMemory();
    for (const [w, orientation, rows] of walk.steps) {
      const a = resolveLayout(walk.n, w, walk.h, memory);
      const label = `N=${walk.n} at ${w}×${walk.h}`;
      assert.equal(a.orientation, orientation, label);
      assert.deepEqual(rowsOf(a), rows, label);
    }
  }
});

test('tile rectangles are bit-identical', () => {
  for (const t of nonEmpty(doc.tiles, 'tiles')) {
    const a = resolveLayout(t.n, t.w, t.h, layoutMemory());
    const [x0, y0, w, h] = t.area_px;
    const rects = tileRects(a.spec, w, h, x0, y0).map((r) => [r.x, r.y, r.w, r.h]);
    assert.deepEqual(rects, t.rects_px, `N=${t.n} ${t.w}×${t.h} @${t.s}`);
  }
});

test('mosaic geometry matches', () => {
  for (const m of nonEmpty(doc.mosaic, 'mosaic')) {
    const g = mosaicGrid(m.w_px, m.h_px, m.count, m.s, orderOf(m.order));
    const label = `${m.count} in ${m.w_px}×${m.h_px} @${m.s} ${m.order}`;
    assert.deepEqual(
      { pitch: g.pitch, cell: g.cell, gutter: g.gutter, minor: g.minor, major: g.major, k: g.k, squares: g.squares, origin_px: [g.ox, g.oy] },
      { pitch: m.pitch, cell: m.cell, gutter: m.gutter, minor: m.minor, major: m.major, k: m.k, squares: m.squares, origin_px: m.origin_px },
      label,
    );
  }
});

test('band edges match, Other and degenerate slabs included', () => {
  for (const b of nonEmpty(doc.bands, 'bands')) {
    const groups = b.groups.map(([id, count]) => ({ id, count }));
    const landscape = b.orientation === LANDSCAPE;
    const length = landscape ? b.w_px : b.h_px;
    const got = bandLayout(groups, length, b.s).map((x) => [x.id, x.count, landscape ? [x.start, 0, x.end - x.start, b.h_px] : [0, x.start, b.w_px, x.end - x.start]]);
    assert.deepEqual(got, b.bands, `${b.groups.length} groups, ${b.w_px}×${b.h_px} @${b.s} ${b.orientation}`);
  }
});

test('field radii, title window and halftone pitch match', () => {
  for (const s of nonEmpty(doc.slabs, 'slabs')) {
    const label = `${s.w}×${s.h}`;
    assert.deepEqual(fieldRadii(s.w, s.h), s.field_r, `${label}: radii`);
    assert.equal(titleWindowSize(s.w, s.h), s.title_win, `${label}: title`);
    assert.equal(halftonePitch(s.w, s.h), s.halftone_pitch, `${label}: halftone`);
  }
});

test('text sizes, line boxes and hairlines match', () => {
  for (const x of nonEmpty(doc.text, 'text')) {
    assert.equal(textSize(x.base, x.t), x.size, `${x.base} at t=${x.t}`);
    assert.equal(lineBox(x.size), x.line_box, `line box of ${x.size}`);
  }
  for (const x of nonEmpty(doc.hairline, 'hairline')) assert.equal(hairlinePx(x.s), x.px, `hairline at ${x.s}`);
});

test('preview edges match §10.11, tiny work areas included', () => {
  // `e: null` is "no tile previews" (past the tile tier), which the mirror spells 0.
  for (const p of nonEmpty(doc.preview, 'preview')) assert.equal(previewEdgeFor(p.n, p.work_px), p.e ?? 0, `N=${p.n} on ${p.work_px.join('×')}`);
});

test('label line metrics match at every text scale', () => {
  for (const l of nonEmpty(doc.labels.lines, 'labels.lines')) {
    const label = `t=${l.t} cap=${l.cap}`;
    assert.equal(labelBaseline(l.t), l.baseline, label);
    assert.equal(secondLine(l.t), l.second, label);
    assert.deepEqual(labelBlockHeights(l.t, l.cap), { line: l.line, block: l.block }, label);
  }
});

test('full label forms match, with hysteresis, start form and chrome hand-off', () => {
  for (const m of nonEmpty(doc.labels.full, 'labels.full')) {
    const label = `full ${m.w}×${m.h} line=${m.line} block=${m.block}`;
    for (const [current, from, form] of m.cases) assert.equal(fullLabelForm(m, current, from), form, `${label} current=${current} from=${from}`);
    for (const [current, blocked, form] of m.clear) {
      assert.equal(
        fullLabelFormClear(m, current, (f) => blocked.includes(f)),
        form,
        `${label} current=${current} blocked=${blocked}`,
      );
    }
  }
});

test('band label forms match, second line and body cap included', () => {
  for (const m of nonEmpty(doc.labels.band, 'labels.band')) {
    const label = `band ${m.w}×${m.h} second=${m.second} cap=${m.cap}`;
    for (const [previous, from, form] of m.cases) {
      assert.equal(bandLabelForm(m.w, m.h, m, m.baseline, m.second_gap, m.cap, previous, from), form, `${label} previous=${previous} from=${from}`);
    }
    for (const [previous, blocked, form] of m.clear) {
      assert.equal(
        bandLabelFormClear(m.w, m.h, m, m.baseline, m.second_gap, m.cap, previous, (f) => blocked.includes(f)),
        form,
        `${label} previous=${previous} blocked=${blocked}`,
      );
    }
  }
});

test('the percent-label decision matches', () => {
  for (const p of nonEmpty(doc.labels.percent, 'labels.percent')) {
    assert.equal(percentLabelsFit(p.min_w, p.min_h, p.error_w, p.baseline, p.cap, p.previous), p.fit, JSON.stringify(p));
  }
});

test('slot forms match: sizes drop, then L1, then hidden; messages are one line', () => {
  for (const m of nonEmpty(doc.labels.slot, 'labels.slot')) {
    const label = `slot ${m.w}×${m.h} title=${m.title} sizes=${m.sizes} pct=${m.pct}`;
    for (const [current, blocked, form, short] of m.cases) {
      const cur = current && { form: current[0], short: current[1] };
      const got = slotForm(m.w, m.h, m, m.baseline, m.second_gap, m.cap, m.line, cur, (f, s) => blocked.some(([bf, bs]) => bf === f && bs === s));
      assert.deepEqual(got, { form, short }, `${label} current=${JSON.stringify(current)} blocked=${JSON.stringify(blocked)}`);
    }
  }
});

test('chrome zones match', () => {
  for (const c of nonEmpty(doc.labels.chrome, 'labels.chrome')) {
    assert.deepEqual(
      chromeZones(c.w, c.touch).map((z) => [z.x, z.y, z.w, z.h]),
      c.zones,
      `${c.w} touch=${c.touch}`,
    );
  }
});

test('IDLE title sizes, hysteresis and baselines match', () => {
  for (const x of nonEmpty(doc.title.sizes, 'title.sizes')) {
    const got = titlePx(x.w, x.h, x.t, 0, (size) => x.c * size);
    assert.deepEqual(got, { win: x.win, size: x.size ?? 0 }, `${x.w}×${x.h} t=${x.t} c=${x.c}`);
  }
  let win = 0;
  for (const [s, expected] of nonEmpty(doc.title.walk, 'title.walk')) {
    win = titleWindowSize(s, s, win);
    assert.equal(win, expected, `S=${s}`);
  }
  for (const [size, title, hint] of nonEmpty(doc.title.baselines, 'title.baselines')) {
    const b = titleBaselines(size);
    assert.deepEqual([b.title, b.hint], [title, hint], `size ${size}`);
  }
});

test('tile hit tests and keyboard neighbours match', () => {
  for (const t of nonEmpty(doc.hits.tiles, 'hits.tiles')) {
    const spec = gridSpec(t.n, t.rows);
    for (const [x, y, i] of t.points) assert.equal(hitTile(spec, t.w_px, t.h_px, x, y), i, `N=${t.n} (${x}, ${y})`);
    for (const [i, left, right, up, down] of t.neighbors) {
      assert.deepEqual(
        [neighbor(spec, i, -1, 0), neighbor(spec, i, 1, 0), neighbor(spec, i, 0, -1), neighbor(spec, i, 0, 1)],
        [left, right, up, down],
        `N=${t.n} rows=${t.rows} from ${i}`,
      );
    }
  }
});

test('mosaic square hit tests and origins match', () => {
  for (const q of nonEmpty(doc.hits.squares, 'hits.squares')) {
    const g = mosaicGrid(q.w_px, q.h_px, q.count, q.s, orderOf(q.order));
    const label = `${q.count} in ${q.w_px}×${q.h_px} @${q.s} ${q.order}`;
    for (const [x, y, rank] of q.points) assert.equal(hitSquare(g, x, y), rank, `${label} (${x}, ${y})`);
    for (const [rank, x, y] of q.origins) {
      const r = squareRect(g, rank);
      assert.deepEqual([r.x, r.y], [x, y], `${label} square ${rank}`);
    }
  }
});

test('middle truncation matches, by characters and by measured width', () => {
  // The desktop measures `cp % 7 + 4` per code point here, a stand-in for shaped text.
  const width = (s) => Array.from(s).reduce((sum, c) => sum + ((c.codePointAt(0) % 7) + 4), 0);
  for (const [text, keep, out] of nonEmpty(doc.truncate.chars, 'truncate.chars')) assert.equal(truncateMiddleChars(text, keep), out, `${text} keep ${keep}`);
  for (const [text, max, out] of nonEmpty(doc.truncate.fit, 'truncate.fit')) assert.equal(truncateMiddle(text, max, width), out, `${text} in ${max}`);
});

test('slab floor and compartment heights match at every text scale', () => {
  for (const [t, floor] of nonEmpty(doc.compartment.slab_floor, 'compartment.slab_floor')) assert.equal(slabFloor(t), floor, `t=${t}`);
  for (const x of nonEmpty(doc.compartment.heights, 'compartment.heights')) {
    const label = `t=${x.t} rows=${x.rows} own line=${x.own_line}`;
    assert.equal(sessionHeight(x.t, x.own_line, x.rows), x.session, `${label}: session`);
    assert.equal(globalHeight(x.t, x.own_line, x.rows), x.global, `${label}: global`);
    assert.equal(filterHeight(x.t, x.own_line, x.session), x.filter, `${label}: filter`);
  }
});

test('compartment rungs match across width sweeps, with hysteresis', () => {
  const scopes = nonEmpty(doc.compartment.scopes, 'compartment.scopes');
  for (const r of nonEmpty(doc.compartment.rungs, 'compartment.rungs')) {
    const plan = chooseRung(scopes[r.scope], r.wc, r.current);
    const label = `${scopes[r.scope].scope} #${r.scope} at Wc ${r.wc} from ${r.current}`;
    assert.deepEqual(
      { rung: plan.rung, rows: plan.rows.map((x) => [x.from, x.to]), strips: plan.strips, width: plan.width, measure: plan.measure },
      { rung: r.rung, rows: r.rows, strips: r.strips, width: r.width, measure: r.measure },
      label,
    );
  }
});

test('global tabs match: beside, own line, then the run around the active tab', () => {
  const t = doc.compartment.tabs;
  for (const c of nonEmpty(t.cases, 'compartment.tabs')) {
    const got = chooseTabs({ wc: c.wc, header: t.header, tabs: t.widths, active: c.active, more: t.more }, c.current);
    assert.deepEqual(got, { form: c.form, shown: c.shown, hidden: c.hidden }, `active ${c.active} at ${c.wc} from ${c.current}`);
  }
});
