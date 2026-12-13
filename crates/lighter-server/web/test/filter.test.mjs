import test from 'node:test';
import assert from 'node:assert/strict';

import { typeCounts, chipText, chipRow, matchTypes, placeholder, fuzzyScore, matchFiles, CHIP_GAP } from '../js/filter.js';
import { normalizeSchema } from '../js/schema.js';

const schema = normalizeSchema({
  common: [],
  groups: [{ id: 'images' }, { id: 'docs' }],
  codecs: [
    { id: 'png', name: 'PNG', group: 'images', extensions: ['png'] },
    { id: 'jpeg', name: 'JPEG', group: 'images', extensions: ['jpg', 'jpeg'] },
    { id: 'svg', name: 'SVG', group: 'images', extensions: ['svg'] },
    { id: 'pdf', name: 'PDF', group: 'docs', extensions: ['pdf'] },
  ],
});

test('types are counted from names, most first, unknown names left out', () => {
  const names = ['a.png', 'b.PNG', 'c.jpg', 'd.jpeg', 'e.png', 'f.pdf', 'g.xyz', undefined];
  const types = typeCounts(names, names.length, schema);
  assert.deepEqual(types.map((t) => [t.id, t.count]), [['png', 3], ['jpeg', 2], ['pdf', 1]]);
  assert.equal(chipText({ name: 'PNG', count: 4210 }), 'PNG 4.2k');
});

test('typing narrows the chips by name or extension', () => {
  const types = typeCounts(['a.png', 'b.jpg', 'c.svg'], 3, schema);
  assert.deepEqual(matchTypes(types, 'jp').map((t) => t.id), ['jpeg']);
  assert.deepEqual(matchTypes(types, '.SVG').map((t) => t.id), ['svg']);
  assert.equal(matchTypes(types, '').length, 3);
});

const many = (n) => Array.from({ length: n }, (_, i) => ({ id: `t${i}`, name: `T${i}`, count: 100 - i }));
const fixed = { width: () => 50, more: () => 30 };

test('the top five fit, the rest page behind +N', () => {
  const types = many(8);
  const row = chipRow(types, { room: 1000, ...fixed });
  assert.deepEqual(row.shown.map((t) => t.id), ['t0', 't1', 't2', 't3', 't4']);
  assert.equal(row.hidden, 3);
  assert.equal(row.next, 1);
  const second = chipRow(types, { room: 1000, page: 1, ...fixed });
  assert.deepEqual(second.shown.map((t) => t.id), ['t5', 't6', 't7']);
  assert.equal(second.hidden, 5);
  assert.equal(second.next, 0, '+N wraps to the first page');
});

test('the selected chip stays first and the row never overflows its room', () => {
  const types = many(8);
  const room = 50 * 3 + CHIP_GAP * 3 + 30; // three chips and +N
  const row = chipRow(types, { selected: 't6', room, ...fixed });
  assert.deepEqual(row.shown.map((t) => t.id), ['t6', 't0', 't1']);
  assert.equal(row.hidden, 5);
  const used = row.shown.length * 50 + (row.shown.length - 1) * CHIP_GAP + CHIP_GAP + 30;
  assert.ok(used <= room);
  const tight = chipRow(types, { selected: 't6', room: 10, ...fixed });
  assert.deepEqual(tight.shown.map((t) => t.id), ['t6'], 'the selection shows even when nothing else fits');
  assert.equal(chipRow([], { room: 500, ...fixed }).shown.length, 0);
});

test('the placeholder counts types and files, and shortens below 160 px', () => {
  assert.equal(placeholder(12, 4210, 400), 'Filter 12 types or 4,210 files…');
  assert.equal(placeholder(1, 1, 400), 'Filter 1 type or 1 file…');
  assert.equal(placeholder(12, 4210, 159), 'Filter…');
});

test('fuzzy matching is case-insensitive and ranks contiguous hits first', () => {
  assert.equal(fuzzyScore('xyz', 'hero.png'), -1);
  assert.ok(fuzzyScore('HRO', 'hero.png') > 0);
  assert.ok(fuzzyScore('hero', 'hero.png') > fuzzyScore('hero', 'the-ho-ro.png'));
  assert.ok(fuzzyScore('logo', 'logo-dark.svg') > fuzzyScore('logo', 'big-logo.svg'));
  const names = ['a/hero.png', 'heron.jpg', 'h-e-r-o.gif', 'other.pdf'];
  const m = matchFiles('hero', names, names.length);
  assert.deepEqual(m.map((x) => x.index), [1, 0, 2], 'word-start hits, earliest first, then scattered ones');
  assert.deepEqual(matchFiles('  ', names, names.length), []);
  assert.equal(matchFiles('e', Array.from({ length: 1000 }, (_, i) => `e${i}`), 1000, 10).length, 10);
});
