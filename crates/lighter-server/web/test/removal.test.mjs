import test from 'node:test';
import assert from 'node:assert/strict';

import { Session } from '../js/session.js';
import { pack, encodeFrame, stateOf, valueOf, decayOf, QUEUED, ACTIVE, DONE } from '../js/cells.js';

const entries = (sizes, group = 0) => sizes.map((size, i) => ({ name: `f${i}.png`, size, group, hash: i }));

test('removing files compacts the page and leaves their totals', () => {
  const s = new Session();
  const a = s.addBatch('single', 1, entries([10]));
  const b = s.addBatch('session', 4, entries([100, 200, 300, 400], 1));
  s.applyFrame(b, encodeFrame([[1, pack({ group: 1, state: DONE, value: 50 })]]));
  const r = s.remove([2, 4]);
  assert.equal(s.count, 3);
  assert.deepEqual(s.names.slice(0, 3), ['f0.png', 'f0.png', 'f2.png']);
  assert.equal(a.offset, 0);
  assert.equal(b.offset, 1);
  assert.equal(b.count, 2);
  assert.equal(b.serverCount, 4);
  assert.deepEqual([...b.map], [0, 2]);
  assert.deepEqual([...b.parked.keys()], [1, 3]);
  assert.equal(r.remap(0), 0);
  assert.equal(r.remap(1), 1);
  assert.equal(r.remap(2), -1);
  assert.equal(r.remap(3), 2);
  assert.equal(r.remap(4), -1);
  assert.deepEqual(s.totals(), { count: 3, inTotal: 410, after: 410, finished: 0 });
  assert.equal(s.groupTotals(1).count, 2);
  assert.equal(s.states[0], 3);
  assert.equal(s.indexOf(b, 2), 2);
  assert.equal(s.indexOf(b, 3), -1);
  assert.deepEqual(s.locate(2), { batch: b, server: 2 });
});

test('frames for removed files keep them current without touching the page', () => {
  const s = new Session();
  const b = s.addBatch('session', 3, entries([100, 200, 300]));
  const r = s.remove([1]);
  const before = s.revision;
  s.applyFrame(b, encodeFrame([
    [1, pack({ state: DONE, value: 40, decay: 31 })],
    [2, pack({ state: ACTIVE, value: 10 })],
  ]));
  assert.equal(stateOf(s.cells[1]), ACTIVE, 'server file 2 sits at page index 1 now');
  assert.ok(s.revision > before);
  const parked = r.entries[0];
  assert.equal(stateOf(parked.cell), DONE);
  assert.equal(decayOf(parked.cell), 0, 'a removed file never pulses');
  s.resultFor(b, 1, 120, 'f1.webp', 97.5);
  assert.equal(parked.out, 120);
  assert.equal(parked.score, 97.5);
  assert.equal(s.totals().finished, 0);
});

test('restore puts files back in server order with their state and totals', () => {
  const s = new Session();
  const b = s.addBatch('session', 4, entries([100, 200, 300, 400]));
  s.applyFrame(b, encodeFrame([[3, pack({ state: DONE, value: 50 })]]));
  s.setResult(3, 200, 'f3.webp');
  const first = s.remove([3]);
  const second = s.remove([0]);
  assert.equal(s.count, 2);
  assert.deepEqual(s.totals(), { count: 2, inTotal: 500, after: 500, finished: 0 });
  // Undo in reverse order; each restore reports where the files went.
  const r2 = s.restore(second.entries);
  assert.equal(r2.entries[0].index, 0);
  assert.equal(r2.remap(0), 1);
  const r1 = s.restore(first.entries);
  assert.equal(r1.entries[0].index, 3);
  assert.equal(b.map, null, 'all files back: identity again');
  assert.equal(b.parked.size, 0);
  assert.deepEqual(s.names.slice(0, 4), ['f0.png', 'f1.png', 'f2.png', 'f3.png']);
  assert.equal(valueOf(s.cells[3]), 50);
  assert.equal(s.outs[3], 200);
  assert.deepEqual(s.totals(), { count: 4, inTotal: 1000, after: 800, finished: 1 });
});

test('restore by server index survives later drops and other removals', () => {
  const s = new Session();
  const b = s.addBatch('session', 3, entries([1, 2, 3]));
  const gone = s.remove([0]);
  const c = s.addBatch('single', 1, [{ name: 'late.png', size: 9, group: 0, hash: 0 }]);
  s.remove([1]); // server file 2 of b
  s.restore(gone.entries);
  assert.deepEqual(s.names.slice(0, s.count), ['f0.png', 'f1.png', 'late.png']);
  assert.equal(c.offset, 2);
  assert.deepEqual([...b.map], [0, 1]);
  assert.equal(s.restore(gone.entries), null, 'a restored entry is not restored twice');
  assert.equal(s.cellOf(b, 2), pack({ hash: 2 }));
  assert.equal(stateOf(s.cellOf(b, 0)), QUEUED);
});

test('removing nothing changes nothing', () => {
  const s = new Session();
  s.addBatch('session', 2, entries([1, 2]));
  const rev = s.structure;
  assert.equal(s.remove([]), null);
  assert.equal(s.remove([5, -1]), null);
  assert.equal(s.structure, rev);
});

test('pulses follow their files through a removal', () => {
  const s = new Session();
  const b = s.addBatch('session', 3, entries([1, 2, 3]));
  s.applyFrame(b, encodeFrame([[2, pack({ state: DONE, value: 10 })]]));
  assert.ok(s.pulses.has(2));
  s.remove([0]);
  assert.deepEqual([...s.pulses], [1]);
});
