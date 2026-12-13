import { test } from 'node:test';
import assert from 'node:assert/strict';

import { FLOATING, PAGE, viewMode, floatingSlab, floatingTop, floatingCompartmentRoom, slabFloor, pageSheetRoom, safeInsets, chromePlacement } from '../js/viewport.js';
import { R0, R1, R2, R4, R5, R6, TABS_BESIDE, TABS_OWN_LINE, TABS_PAGED, chooseRung, chooseTabs, rungHeight, sessionHeight, globalHeight, filterHeight } from '../js/rungs.js';

test('Page mode on touch-first devices and small viewports, Floating otherwise (§10.12)', () => {
  const cases = [
    [390, 844, true, PAGE],
    [844, 390, true, PAGE],
    [1024, 1366, true, PAGE],
    [360, 640, false, PAGE],
    [599, 800, false, PAGE],
    [800, 399, false, PAGE],
    [2560, 360, false, PAGE],
    [600, 400, false, FLOATING],
    [800, 800, false, FLOATING],
    [1280, 720, false, FLOATING],
    [1920, 1080, false, FLOATING],
  ];
  for (const [w, h, coarse, mode] of cases) assert.equal(viewMode(w, h, coarse), mode, `${w}×${h} coarse=${coarse}`);
});

test('Floating slab sizes', () => {
  assert.deepEqual(floatingSlab(1280, 720), { w: 920, h: 336 });
  assert.deepEqual(floatingSlab(1920, 1080), { w: 920, h: 336 });
  assert.deepEqual(floatingSlab(800, 800), { w: 760, h: 278 });
  assert.deepEqual(floatingSlab(640, 420), { w: 600, h: 219 });
  assert.deepEqual(floatingSlab(1280, 500, 145), { w: 920, h: 315 }, 'the compartment takes height first');
  assert.deepEqual(floatingSlab(1280, 420, 237), { w: 920, h: 200 }, 'never below 200');
  assert.deepEqual(floatingSlab(1280, 720, 0, true), { w: 1240, h: 680 }, '+ fills the viewport');
  assert.deepEqual(floatingSlab(1280, 720, 145, true), { w: 1240, h: 535 });
  assert.equal(floatingTop(720, 336, 0), 192);
  assert.equal(floatingTop(500, 336, 145), 20, 'moves up only when the page would overflow');
  assert.equal(floatingCompartmentRoom(500, 315), 145);
});

test('Page sheet and safe areas', () => {
  assert.equal(slabFloor(1), 120);
  // At this scale the body rounds to 34 px and its line box to 43 px.
  assert.equal(slabFloor(2.25), 138);
  assert.equal(pageSheetRoom(844, 844, 1), 506, '60 % of the visual viewport');
  assert.equal(pageSheetRoom(390, 390, 1), 234);
  assert.equal(pageSheetRoom(300, 300, 1), 180, 'the slab keeps its floor');
  assert.equal(pageSheetRoom(216, 216, 1, 174), 129, 'yields toward the strip, inside 60 %');
  assert.deepEqual(safeInsets({ top: 47, right: 0, bottom: 34, left: 0 }), { top: 56, right: 20, bottom: 43, left: 20 });
  assert.deepEqual(chromePlacement(FLOATING, 920), { line: 26, left: 20, gear: 893 });
  assert.deepEqual(chromePlacement(PAGE, 390, { top: 47 }), { line: 73, left: 20, gear: 363 });
  assert.deepEqual(chromePlacement(PAGE, 844, { top: 0, left: 47, right: 47 }), { line: 26, left: 56, gear: 781 });
});

// Widths in px at t = 1, measured from the desktop's fonts (Inter 16 values, Inter 11 +8 % labels).
// Measure the widest choice for a single value and the whole strip for expanded choices.
const INTENSITY = { label: 68, value: 76, strip: 262 };
const MAX_SIZE = { label: 58, value: 38, strip: null };
const FORMAT = { label: 52, value: 45, strip: null };
const METADATA = { label: 68, value: 38, strip: null };
const OUTPUT_STRIP = { label: 52, value: 70, strip: 142 };

const session = { scope: 'session', header: 210, apply: null, params: [INTENSITY, MAX_SIZE, FORMAT, METADATA] };
const global = { scope: 'global', header: 180, apply: null, params: [INTENSITY, MAX_SIZE, OUTPUT_STRIP, METADATA] };
const rows = (plan) => plan.rows.map((r) => [r.from, r.to]);

test('§10.13 rung choices: images session at 920, 560 and 360', () => {
  const r920 = chooseRung(session, 880);
  assert.equal(r920.rung, R0);
  assert.equal(r920.width, 830, 'header 210 + 262 + 58 + 52 + 68, gaps 45');
  assert.equal(rungHeight(r920, 'session', 1), 84);
  const r560 = chooseRung(session, 520);
  assert.equal(r560.rung, R4);
  assert.equal(rungHeight(r560, 'session', 1), 118);
  const r360 = chooseRung(session, 320);
  assert.equal(r360.rung, R5);
  assert.deepEqual(rows(r360), [[0, 1], [1, 4]], 'INTENSITY alone, then MAX SIZE, FORMAT, METADATA');
  assert.deepEqual(r360.strips, [true, false, false, false], 'INTENSITY keeps its strip');
  assert.equal(rungHeight(r360, 'session', 1), 181);
});

test('§10.13 rung choices: global defaults at 920, 426 and 360', () => {
  const tabs = [18, 48, 34, 38, 39, 31, 32]; // All Images Docs Video Audio Misc Shell, Inter 15
  const g920 = chooseRung(global, 880);
  assert.equal(g920.rung, R0);
  assert.ok(g920.headerLine, 'the global header always has a line of its own');
  const t920 = chooseTabs({ wc: 880, header: 180, tabs, active: 0, more: 24 });
  assert.equal(t920.form, TABS_BESIDE, 'tabs beside the title');
  assert.equal(rungHeight(g920, 'global', 1, false), 145);

  const g426 = chooseRung(global, 386);
  assert.equal(g426.rung, R2);
  assert.equal(g426.rows.length, 1);
  const t426 = chooseTabs({ wc: 386, header: 180, tabs, active: 0, more: 24 });
  assert.equal(t426.form, TABS_OWN_LINE, 'tabs on their own line');
  assert.equal(rungHeight(g426, 'global', 1, true), 174);

  const g360 = chooseRung(global, 320);
  assert.equal(g360.rung, R5);
  assert.deepEqual(rows(g360), [[0, 2], [2, 4]], 'INTENSITY, MAX SIZE / OUTPUT strip, METADATA');
  assert.deepEqual(g360.strips, [false, false, true, false]);
  const t360 = chooseTabs({ wc: 320, header: 180, tabs, active: 0, more: 24 });
  assert.equal(t360.form, TABS_PAGED);
  assert.deepEqual(t360.shown, [0, 1, 2, 3, 4], '[All] Images Docs Video Audio +2');
  assert.equal(t360.hidden, 2);
  assert.deepEqual(chooseTabs({ wc: 320, header: 180, tabs, active: 6, more: 24 }).shown, [2, 3, 4, 5, 6], 'the active tab always shows');
  assert.equal(rungHeight(g360, 'global', 1, true), 237);
});

test('rungs: a roomier rung returns only with 8 px to spare', () => {
  // R0 needs 830 px; below it R1, and widening to 837 is not enough to return.
  assert.equal(chooseRung(session, 830).rung, R0);
  assert.equal(chooseRung(session, 829).rung, R1);
  assert.equal(chooseRung(session, 837, R1).rung, R1);
  assert.equal(chooseRung(session, 838, R1).rung, R0);
  assert.equal(chooseRung(session, 829, R0).rung, R1, 'a tighter rung takes over at once');
  for (let wc = 160; wc < 860; wc += 1) {
    const a = chooseRung(session, wc + 2);
    const b = chooseRung(session, wc - 2, a.rung);
    const c = chooseRung(session, wc + 2, b.rung);
    assert.equal(c.rung, b.rung, `±2 px at ${wc}`);
  }
});

test('rungs never exceed the content width and heights never grow with width', () => {
  let last = Infinity;
  for (let w = 200; w <= 1600; w += 10) {
    const plan = chooseRung(session, w - 40);
    if (plan.rung < R6) assert.ok(plan.width <= w - 40, `${w}: ${plan.width}`);
    const h = rungHeight(plan, 'session', 1);
    assert.ok(h <= last, `${w}: ${h} after ${last}`);
    last = h;
    assert.ok(plan.measure <= w - 40 && plan.measure >= Math.min(w - 40, 880));
  }
  assert.equal(chooseRung(session, 80).rung, R5, 'one param per row still fits');
  const r6 = chooseRung(session, 60);
  assert.equal(r6.rung, R6, 'below the minimum, values truncate');
  assert.ok(r6.columns.every((c) => c <= 60), 'R6 caps every column at Wc');
});

test('Apply counts only where it shares the row; the global scope skips R3 and R4', () => {
  const pending = { ...session, apply: 120 };
  assert.equal(chooseRung(pending, 995).width, 995, 'R0: 830 + 45 + 120');
  assert.equal(chooseRung(pending, 994).rung, R1);
  assert.equal(chooseRung({ ...global, apply: 120 }, 880).width, chooseRung(global, 880).width, 'Apply sits on the global header line');
  for (let wc = 100; wc < 900; wc += 7) assert.ok(![3, 4].includes(chooseRung(global, wc).rung), `${wc}`);
});

test('R5 keeps order, prefers strips, then the narrowest widest row; ties fill earlier rows', () => {
  const p = (value, strip = null) => ({ label: 50, value, strip });
  const wide = { scope: 'session', header: 900, apply: null };
  assert.deepEqual(rows(chooseRung({ ...wide, params: [p(100), p(100), p(100)] }, 240)), [[0, 2], [2, 3]], 'ties fill earlier rows first');
  const plan = chooseRung({ ...wide, params: [p(60, 200), p(100), p(150)] }, 240);
  assert.equal(plan.rung, R5);
  assert.deepEqual(rows(plan), [[0, 2], [2, 3]], 'a split whose other row overflows is not a layout');
  assert.deepEqual(plan.strips, [false, false, false]);
});

test('compartment heights grow only through their line boxes (§10.10)', () => {
  assert.deepEqual([sessionHeight(1, false, 1), sessionHeight(1, true, 1), sessionHeight(1, true, 2)], [84, 118, 181]);
  assert.deepEqual([globalHeight(1, false, 1), globalHeight(1, true, 1), globalHeight(1, true, 2)], [145, 174, 237]);
  assert.equal(filterHeight(1, true, 84), 84, '45 + 39');
  assert.equal(filterHeight(1, false, 118), 163, '45 + the session height');
  // t = 2: label 11 → 22 (line box 28, +14), value 16 → 32 (line box 40, +20).
  assert.equal(sessionHeight(2, false, 1), 84 + 14 + 20);
  assert.equal(sessionHeight(2, true, 2), 84 + 34 + 14 + 2 * (14 + 20) + 63);
  assert.equal(sessionHeight(4, true, 2), sessionHeight(3, true, 2), 't clamps at 3');
});
