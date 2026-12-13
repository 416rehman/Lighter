import test from 'node:test';
import assert from 'node:assert/strict';

import { Session, PAGE_SHIFT } from '../js/session.js';
import { pack, encodeFrame, decayOf, QUEUED, ACTIVE, DONE, FINAL, ERROR_VALUE, DECAY_MAX } from '../js/cells.js';

const entries = (sizes, group = 0) => sizes.map((size, i) => ({ name: `f${i}.png`, size, group, hash: i }));

test('downloads require a retained result, including unchanged originals', () => {
  const s = new Session();
  const one = s.addBatch('single', 1, entries([2000]));
  s.setCell(0, pack({ state: DONE, value: 25 }));
  assert.equal(s.canDownload(0), false);
  one.result = { blob: new Blob(['compressed']) };
  assert.equal(s.canDownload(0), true);
  const many = s.addBatch('session', 3, entries([400, 500, 600]));
  s.setCell(1, pack({ state: FINAL, value: 0 }));
  assert.equal(s.canDownload(1), false);
  many.id = 'retained';
  assert.equal(s.canDownload(1), true);
  s.setCell(2, pack({ state: ACTIVE }));
  s.setCell(3, pack({ state: FINAL, value: ERROR_VALUE }));
  assert.equal(s.canDownload(2), false);
  assert.equal(s.canDownload(3), false);
  assert.equal(s.canDownload(4), false);
});

test('a new batch is queued and its savings label has nothing finished yet', () => {
  const s = new Session();
  const b = s.addBatch('session', 3, entries([100, 200, 300]));
  assert.equal(b.offset, 0);
  assert.equal(s.count, 3);
  assert.equal(s.states[0], 3);
  assert.deepEqual(s.totals(), { count: 3, inTotal: 600, after: 600, finished: 0 });
});

test('frames update totals: estimates from savings, then exact results', () => {
  const s = new Session();
  const b = s.addBatch('session', 3, entries([100, 200, 300]));
  s.applyFrame(b, encodeFrame([
    [0, pack({ state: DONE, value: 50 })],
    [1, pack({ state: ACTIVE, value: 40 })],
    [2, pack({ state: FINAL, value: ERROR_VALUE })],
  ]));
  assert.equal(s.activeCount, 1);
  assert.equal(s.finishedCount, 2);
  assert.equal(s.errorCount, 1);
  // File 0 is estimated at 50 %, the error keeps its input size, the active file is pending.
  assert.deepEqual(s.totals(), { count: 3, inTotal: 600, after: 50 + 300 + 200, finished: 2 });
  s.setResult(0, 42, 'f0.webp');
  assert.equal(s.totals().after, 42 + 300 + 200);
  assert.equal(s.outputNames[0], 'f0.webp');
});

test('a later batch is offset and frames address it batch-relative', () => {
  const s = new Session();
  s.addBatch('single', 1, entries([10]));
  const b = s.addBatch('session', 2, entries([20, 30]));
  assert.equal(b.offset, 1);
  s.applyFrame(b, encodeFrame([[1, pack({ state: DONE, value: 10 })]]));
  assert.equal(s.cells[0], pack({ hash: 0 }));
  assert.equal(s.finishedCount, 1);
  assert.equal(s.batchOf(2), b);
});

test('starting a job leaves the decay pulse for its result', () => {
  const s = new Session();
  s.addBatch('session', 1, entries([10]));
  s.setCell(0, pack({ state: ACTIVE, value: 10 }));
  assert.equal(decayOf(s.cells[0]), 0);
  assert.equal(s.pulses.size, 0);
  s.setCell(0, pack({ state: DONE, value: 20 }));
  assert.equal(decayOf(s.cells[0]), DECAY_MAX);
});

test('completion starts a decay pulse that ticks down to zero', () => {
  const s = new Session();
  s.addBatch('single', 1, entries([10]));
  s.setCell(0, pack({ state: DONE, value: 20 }));
  assert.equal(decayOf(s.cells[0]), DECAY_MAX);
  assert.ok(s.pulses.has(0));
  let alive = true;
  for (let i = 0; i < 120 && alive; i += 1) alive = s.tick(1 / 60);
  assert.equal(alive, false);
  assert.equal(decayOf(s.cells[0]), 0);
  assert.equal(s.pulses.size, 0);
});

test('a snapshot restates cells without pulses; later frames pulse', () => {
  const s = new Session();
  const b = s.addBatch('session', 3, entries([10, 20, 30]));
  // A reattach snapshot: two finished files (one still carrying server decay) and one active.
  s.applyFrame(b, encodeFrame([
    [0, pack({ state: DONE, value: 20 })],
    [1, pack({ state: DONE, value: 30, decay: 12 })],
    [2, pack({ state: ACTIVE, value: 50 })],
  ]), true);
  assert.equal(decayOf(s.cells[0]), 0);
  assert.equal(decayOf(s.cells[1]), 0);
  assert.equal(s.pulses.size, 0);
  assert.equal(s.finishedCount, 2);
  // The next delta is news: the file that just finished pulses.
  s.applyFrame(b, encodeFrame([[2, pack({ state: DONE, value: 40 })]]));
  assert.equal(decayOf(s.cells[2]), DECAY_MAX);
  assert.deepEqual([...s.pulses], [2]);
});

test('dirty pages coalesce into upload ranges', () => {
  const s = new Session();
  const page = 1 << PAGE_SHIFT;
  const b = s.addBatch('session', page * 3, null);
  const ranges = [];
  s.takeDirty((from, to) => ranges.push([from, to]));
  assert.deepEqual(ranges, [[0, page * 3]], 'everything is dirty after a new batch');
  ranges.length = 0;
  s.applyFrame(b, encodeFrame([
    [page + 5, pack({ group: 4, state: ACTIVE })],
    [page * 2 + 1, pack({ group: 4, state: ACTIVE })],
  ]));
  s.takeDirty((from, to) => ranges.push([from, to]));
  assert.deepEqual(ranges, [[page, page * 3]]);
  ranges.length = 0;
  s.takeDirty((from, to) => ranges.push([from, to]));
  assert.deepEqual(ranges, []);
});

test('a group change re-bands the order and moves per-group totals', () => {
  const s = new Session();
  const b = s.addBatch('session', 3, entries([100, 200, 300], 0));
  s.ensureOrder();
  assert.deepEqual(s.groups, [{ id: 0, first: 0, count: 3 }]);
  s.applyFrame(b, encodeFrame([[1, pack({ group: 1, state: QUEUED })]]));
  assert.ok(s.orderDirty);
  assert.equal(s.ensureOrder(), true);
  assert.deepEqual(s.groups, [
    { id: 0, first: 0, count: 2 },
    { id: 1, first: 2, count: 1 },
  ]);
  assert.deepEqual(Array.from(s.order.subarray(0, 3)), [0, 2, 1]);
  assert.equal(s.inverse[1], 2);
  assert.equal(s.groupTotals(1).inTotal, 200);
  assert.equal(s.groupTotals(0).inTotal, 400);
});

test('remote totals stand in for sizes this page never saw', () => {
  const s = new Session();
  const b = s.addBatch('session', 1000, null);
  s.setRemoteTotals(b, { in: 1e6, in_done: 4e5, out_done: 1e5, groups: [{ index: 0, in: 1e6, in_done: 4e5, out_done: 1e5 }] });
  assert.deepEqual(s.totals(), { count: 1000, inTotal: 1e6, after: 1e5 + 6e5, finished: 0 });
  assert.equal(s.groupTotals(0).after, 7e5);
});
