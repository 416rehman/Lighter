import test from 'node:test';
import assert from 'node:assert/strict';

import { pastedInput } from '../js/paste.js';

function event(text, files = [], types = ['text/plain']) {
  return {
    clipboardData: { files, types, getData: (type) => type === types[0] ? text : '' },
  };
}

test('structured clipboard text uses the desktop filename and preserves the original UTF-8 bytes', async () => {
  for (const [text, ext, type] of [
    ['\uFEFF  <?xml version="1.0"?>\n<!-- note --> <svg viewBox="0 0 2 2"/>', 'svg', 'image/svg+xml'],
    ['<svg/>', 'svg', 'image/svg+xml'],
    ['<?xml version="1.0"?>\n<svgNotes>café</svgNotes>', 'xml', 'application/xml'],
    ['<root/>', 'xml', 'application/xml'],
    ['  {\n  "name": "süß"\n}\n', 'json', 'application/json'],
    ['[{"id":1},{"id":2}]', 'json', 'application/json'],
    ['\n{"id":1}\r\n\n [2,3] \n', 'jsonl', 'application/x-ndjson'],
  ]) {
    const result = pastedInput(event(text));
    assert.equal(result.clipboard, false);
    assert.equal(result.files.length, 1);
    const [file] = result.files;
    assert.equal(file.name, 'Clipboard.' + ext);
    assert.equal(file.type, type);
    assert.deepEqual(await file.bytes(), new TextEncoder().encode(text));
    assert.equal(pastedInput(event(text, [], [type])).files[0].name, file.name);
  }
});

test('browser paths, unsupported strings and URI lists never become uploads', () => {
  for (const text of ['"C:\\a b\\x.xml"', 'D:/file.json', '\\\\server\\a b', '/tmp/a', 'file:///tmp/x', '~/x', '../x']) {
    const result = pastedInput(event(text));
    assert.match(result.message, /browse/);
    assert.ok(!result.message.includes(text));
    assert.equal(result.files, undefined);
  }
  for (const text of ['private plain text', '42', '{oops', '{"a":1}\nnot json', '[token]', '<!-- note -->']) {
    const result = pastedInput(event(text));
    assert.match(result.message, /JSON/);
    assert.equal(result.files, undefined);
  }
  assert.match(pastedInput(event('file:///tmp/x', [], ['text/uri-list'])).message, /browse/);
  assert.equal(pastedInput(event('  ')), null);
});

test('pasting in an editor or token input does not inspect clipboard data', () => {
  const input = { closest: (selector) => selector.includes('input') };
  const e = { get clipboardData() { throw new Error('clipboard must not be read'); } };
  assert.equal(pastedInput(e, input), null);
  e.target = { closest: (selector) => selector.includes('contenteditable') };
  assert.equal(pastedInput(e), null);
  e.target = null;
  e.defaultPrevented = true;
  assert.equal(pastedInput(e), null);
});

test('clipboard files take priority over text and URI lists, preserving the PNG round trip', () => {
  const file = new File(['x'], 'source.json', { type: 'application/json' });
  const input = pastedInput(event('{"other":true}', [file], ['text/uri-list']));
  assert.deepEqual(input.files, [file]);
  assert.equal(input.clipboard, false);
  const image = new File(['img'], 'image.png', { type: 'image/png' });
  const copied = pastedInput(event('', [image]));
  assert.equal(copied.clipboard, true);
  assert.match(copied.files[0].name, /^pasted-\d+-1\.png$/);
  assert.equal(pastedInput(event('', [image], ['text/uri-list'])).clipboard, false);
});
