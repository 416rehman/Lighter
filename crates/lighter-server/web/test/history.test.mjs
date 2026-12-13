import test from 'node:test';
import assert from 'node:assert/strict';

import { History } from '../js/history.js';

const counter = () => {
  const log = [];
  const step = (name) => ({ label: name, undo: () => log.push(`undo ${name}`), redo: () => log.push(`redo ${name}`) });
  return { log, step };
};

test('undo and redo walk the steps in order', () => {
  const h = new History();
  const { log, step } = counter();
  h.push(step('a'));
  h.push(step('b'));
  assert.equal(h.undo().label, 'b');
  assert.equal(h.undo().label, 'a');
  assert.equal(h.undo(), null);
  assert.equal(h.redo().label, 'a');
  assert.deepEqual(log, ['undo b', 'undo a', 'redo a']);
  assert.ok(h.canUndo && h.canRedo);
});

test('a new step forgets what was undone', () => {
  const h = new History();
  const { step } = counter();
  h.push(step('a'));
  h.undo();
  h.push(step('c'));
  assert.equal(h.canRedo, false);
  assert.equal(h.redo(), null);
});

test('the oldest steps fall off past the limit', () => {
  const h = new History(2);
  const { step } = counter();
  h.push(step('a'));
  h.push(step('b'));
  h.push(step('c'));
  assert.equal(h.undo().label, 'c');
  assert.equal(h.undo().label, 'b');
  assert.equal(h.undo(), null);
  h.clear();
  assert.equal(h.canRedo, false);
});
