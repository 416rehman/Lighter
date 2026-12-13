import { test } from 'node:test';
import assert from 'node:assert/strict';

import {
  ACTIVE,
  DONE,
  FINAL,
  QUEUED,
  applyFrame,
  decayOf,
  encodeFrame,
  groupOf,
  hashOf,
  isError,
  isFinished,
  isOptimal,
  nameHash,
  pack,
  pipOf,
  stateOf,
  unpack,
  valueOf,
  withDecay,
  withGroup,
  withPip,
} from '../js/cells.js';

test('bit layout matches ARCHITECTURE.md §5', () => {
  assert.equal(pack({ group: 0xab }), 0xab);
  assert.equal(pack({ state: 3 }), 3 << 8);
  assert.equal(pack({ pip: 1 }), 1 << 10);
  assert.equal(pack({ value: 0xff }), 0xff << 11);
  assert.equal(pack({ hash: 0xff }), 0xff << 19);
  assert.equal(pack({ decay: 31 }), (31 << 27) >>> 0);
  // All fields at once, and the top bit stays unsigned.
  const all = pack({ group: 255, state: 3, pip: 1, value: 255, hash: 255, decay: 31 });
  assert.equal(all, 0xffffffff);
});

test('pack and unpack round-trip', () => {
  const fields = { group: 4, state: DONE, pip: 1, value: 88, hash: 201, decay: 17 };
  const v = pack(fields);
  assert.deepEqual(unpack(v), fields);
  assert.equal(groupOf(v), 4);
  assert.equal(stateOf(v), DONE);
  assert.equal(pipOf(v), 1);
  assert.equal(valueOf(v), 88);
  assert.equal(hashOf(v), 201);
  assert.equal(decayOf(v), 17);
});

test('state 3 distinguishes optimal from error', () => {
  const optimal = pack({ state: FINAL, value: 0 });
  const error = pack({ state: FINAL, value: 255 });
  assert.ok(isOptimal(optimal) && !isError(optimal));
  assert.ok(isError(error) && !isOptimal(error));
  assert.ok(isFinished(optimal) && isFinished(error) && isFinished(pack({ state: DONE })));
  assert.ok(!isFinished(pack({ state: ACTIVE })) && !isFinished(pack({ state: QUEUED })));
});

test('field setters keep the other bits', () => {
  const v = pack({ group: 2, state: ACTIVE, value: 64, hash: 9, decay: 3 });
  assert.deepEqual(unpack(withDecay(v, 31)), { ...unpack(v), decay: 31 });
  assert.deepEqual(unpack(withPip(v, 1)), { ...unpack(v), pip: 1 });
  assert.deepEqual(unpack(withPip(withPip(v, 1), 0)), unpack(v));
  assert.deepEqual(unpack(withGroup(v, 200)), { ...unpack(v), group: 200 });
  assert.ok(withDecay(v, 31) >= 0);
});

test('frames are little-endian 8-byte updates', () => {
  const frame = encodeFrame([
    [0, 0x01020304],
    [2, 0xffffffff],
  ]);
  const bytes = new Uint8Array(frame);
  assert.deepEqual([...bytes.slice(0, 8)], [0, 0, 0, 0, 4, 3, 2, 1]);
  assert.deepEqual([...bytes.slice(8, 16)], [2, 0, 0, 0, 255, 255, 255, 255]);
});

test('applyFrame updates cells and reports changes', () => {
  const cells = new Uint32Array(4);
  const seen = [];
  const a = pack({ group: 1, state: ACTIVE, value: 10 });
  const b = pack({ group: 1, state: DONE, value: 80 });
  const n = applyFrame(encodeFrame([[1, a], [3, b], [1, a]]), cells, (i, prev, next) => seen.push([i, prev, next]));
  assert.equal(n, 3);
  assert.deepEqual([...cells], [0, a, 0, b]);
  // The repeated identical update applies but is not a change.
  assert.deepEqual(seen, [
    [1, 0, a],
    [3, 0, b],
  ]);
});

test('applyFrame ignores indices past the limit and rejects ragged frames', () => {
  const cells = new Uint32Array(8);
  const n = applyFrame(encodeFrame([[2, 7], [6, 9]]), cells, null, 4);
  assert.equal(n, 1);
  assert.equal(cells[2], 7);
  assert.equal(cells[6], 0);
  assert.throws(() => applyFrame(new ArrayBuffer(12), cells), RangeError);
});

test('applyFrame handles unaligned views', () => {
  const frame = new Uint8Array(encodeFrame([[1, 42]]));
  const padded = new Uint8Array(frame.length + 1);
  padded.set(frame, 1);
  const cells = new Uint32Array(2);
  assert.equal(applyFrame(padded.subarray(1), cells), 1);
  assert.equal(cells[1], 42);
});

test('nameHash is stable and 8-bit', () => {
  const h = nameHash('studio_hero.png');
  assert.equal(h, nameHash('studio_hero.png'));
  assert.ok(h >= 0 && h <= 255);
  assert.notEqual(nameHash('a.png'), nameHash('b.png'));
});
