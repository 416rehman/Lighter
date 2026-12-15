import { test } from 'node:test';
import assert from 'node:assert/strict';

import {
  Overrides,
  displayValue,
  normalizeSchema,
  parseValue,
  stepValue,
  validateValue,
  wireValue,
} from '../js/schema.js';
import { Spring, STRUCTURE, Tween, staggerDelay } from '../js/motion.js';

test('draft settings count overlapping tiers once and leave applied values intact until confirmed', () => {
  const schema = normalizeSchema(JSON_SCHEMA);
  const session = { count: 3, names: ['one.svg', 'two.svg', 'report.pdf'], cells: [0, 0, 1] };
  const applied = new Overrides();
  const first = { type: 'file', index: 0 };
  const group = { type: 'group', group: 'images' };
  const codec = { type: 'codec', codec: 'svg' };
  const all = { type: 'all' };
  applied.set(first, 'max_size', 2048);
  const draft = applied.clone();
  const pending = () => draft.changesSince(applied, schema, session);
  assert.equal(pending().count, 0);
  draft.clear(first);
  assert.equal(pending().count, 1);
  assert.equal(pending().sessionChanged, false);
  assert.deepEqual([...pending().files], [0]);
  assert.equal(applied.explicit(first, 'max_size'), 2048);
  draft.set(codec, 'intensity', 2);
  assert.equal(pending().count, 2);
  draft.set(group, 'intensity', 1);
  assert.equal(pending().count, 2);
  assert.equal(pending().affects(2), false);
  draft.set(all, 'max_size', null);
  assert.equal(pending().count, 3);
  assert.deepEqual(applied.sessionConfig(schema), {});
  draft.set(first, 'max_size', 2048);
  draft.delete(all, 'max_size');
  draft.clear(group);
  draft.clear(codec);
  assert.equal(pending().count, 0);
});

test('scope edits work before upload and on both sides of the former 50-file cutoff', () => {
  const schema = normalizeSchema(JSON_SCHEMA);
  const applied = new Overrides();
  const draft = applied.clone();
  draft.set({ type: 'all' }, 'intensity', 0);
  for (const count of [0, 1, 49, 50, 1_000_000]) {
    assert.equal(draft.changesSince(applied, schema, { count }).count, count);
  }
});

const JSON_SCHEMA = {
  $schema: 'https://json-schema.org/draft/2020-12/schema',
  type: 'object',
  properties: {
    all: {
      type: 'object',
      'x-lighter-scope': 'all',
      properties: {
        intensity: {
          title: 'INTENSITY',
          type: 'string',
          enum: ['lossless', 'balanced', 'aggressive'],
          'x-lighter-labels': ['Lossless', 'Balanced', 'Aggressive'],
          default: 'balanced',
        },
        max_size: { title: 'MAX SIZE', type: ['integer', 'null'], minimum: 1, default: null, 'x-lighter-kind': 'byte_size' },
        output: { title: 'OUTPUT', type: 'string', enum: ['beside', 'overwrite'], default: 'beside' },
        metadata: { title: 'METADATA', type: 'string', enum: ['strip', 'keep'], 'x-lighter-labels': ['Strip', 'Keep'], default: 'strip' },
      },
    },
    images: {
      type: 'object',
      title: 'Images',
      'x-lighter-scope': 'group',
      'x-lighter-index': 0,
      properties: {
        format: {
          title: 'FORMAT',
          type: 'string',
          enum: ['auto', 'keep', 'webp', 'avif', 'jxl', 'jpeg', 'png'],
          'x-lighter-labels': ['Auto', 'Keep', 'WebP', 'AVIF', 'JXL', 'JPEG', 'PNG'],
          default: 'auto',
        },
      },
    },
    docs: {
      type: 'object',
      title: 'Docs',
      'x-lighter-scope': 'group',
      'x-lighter-index': 1,
      properties: { dpi: { title: 'DPI', type: 'number', minimum: 36, maximum: 600, multipleOf: 1, default: 150 } },
    },
    svg: {
      type: 'object',
      title: 'SVG',
      'x-lighter-scope': 'codec',
      'x-lighter-group': 'images',
      'x-lighter-extensions': ['svg', 'svgz'],
      properties: {
        precision: { title: 'PRECISION', type: 'number', minimum: 0, maximum: 8, multipleOf: 1, default: 2 },
        minify_ids: { title: 'IDS', type: 'boolean', default: true },
      },
    },
    pdf: { type: 'object', title: 'PDF', 'x-lighter-group': 'docs', 'x-lighter-extensions': ['pdf'], properties: {} },
  },
};

test('JSON Schema with x-lighter annotations normalizes into scopes', () => {
  const s = normalizeSchema(JSON_SCHEMA);
  assert.deepEqual(
    s.common.map((p) => [p.key, p.kind]),
    [
      ['intensity', 'enum'],
      ['max_size', 'bytes'],
      ['output', 'enum'],
      ['metadata', 'enum'],
    ],
  );
  assert.equal(s.common[0].defaultValue, 1);
  assert.deepEqual(s.common[0].options, ['Lossless', 'Balanced', 'Aggressive']);
  assert.equal(s.common[1].defaultValue, null);
  assert.equal(s.group('docs').params[0].kind, 'number');
  assert.equal(s.codec('svg').group, 'images');
  assert.equal(s.codec('pdf').group, 'docs');
  assert.equal(s.groups.length, 5, 'built-in groups are always present');
  assert.deepEqual(
    s.groups.map((g) => g.id),
    ['images', 'docs', 'video', 'audio', 'misc'],
  );
  // Output never shows in the mirror.
  assert.ok(!s.commonParams().some((p) => p.key === 'output'));
});

test('files are grouped by codec extension, then by the built-in table', () => {
  const s = normalizeSchema(JSON_SCHEMA);
  assert.equal(s.codecForName('logo.SVG').id, 'svg');
  assert.equal(s.groupIdForName('logo.svg'), 'images');
  assert.equal(s.groupIdForName('deck.pdf'), 'docs');
  assert.equal(s.groupIdForName('clip.mp4'), 'video');
  assert.equal(s.groupIdForName('README'), 'misc');
  assert.equal(s.groupIndexForName('deck.pdf'), 1);
  assert.ok(s.knowsExtensions);
});

test('SchemaDoc-shaped schemas are accepted too', () => {
  const s = normalizeSchema({
    common: [{ key: 'intensity', label: 'INTENSITY', kind: { Enum: { options: ['Lossless', 'Balanced', 'Aggressive'], default_idx: 1 } } }],
    groups: [{ id: 'docs', display_name: 'Docs', params: [{ key: 'dpi', label: 'DPI', kind: { Number: { min: 36, max: 600, step: 1, default: 150, unit: '' } } }] }],
    codecs: [{ id: 'pdf', display_name: 'PDF', group: 'docs', extensions: ['pdf'], params: [{ key: 'limit', kind: { ByteSize: { default: 2000000 } } }] }],
  });
  assert.equal(s.common[0].defaultValue, 1);
  assert.equal(s.group('docs').params[0].defaultValue, 150);
  assert.equal(s.codec('pdf').params[0].kind, 'bytes');
  assert.equal(s.codec('pdf').params[0].defaultValue, 2_000_000);
});

test('scope parameter lists', () => {
  const s = normalizeSchema(JSON_SCHEMA);
  const keys = (scope) => s.paramsFor(scope).map((e) => e.param.key);
  assert.deepEqual(keys({ type: 'all' }), ['intensity', 'max_size', 'metadata']);
  assert.deepEqual(keys({ type: 'group', group: 'docs' }), ['intensity', 'max_size', 'metadata', 'dpi']);
  assert.deepEqual(keys({ type: 'group', group: 'images', only: true }), ['format']);
  assert.deepEqual(keys({ type: 'file', group: 'images', codec: 'svg' }), [
    'intensity',
    'max_size',
    'metadata',
    'format',
    'precision',
    'minify_ids',
  ]);
});

test('Max size percentages stay relative through defaults, edits, requests and stepping', () => {
  const doc = structuredClone(JSON_SCHEMA);
  doc.properties.all.properties.max_size.default = '75%';
  const schema = normalizeSchema(doc);
  const size = schema.common.find((p) => p.key === 'max_size');
  assert.equal(size.defaultValue, '75%');
  assert.equal(parseValue(size, '60'), 60);
  assert.equal(parseValue(size, ' 60 % '), '60%');
  for (const value of ['1%', '60%', '100%']) {
    assert.equal(displayValue(size, validateValue(size, parseValue(size, value))), value);
    assert.equal(wireValue(size, value), value);
  }
  for (const value of ['0%', '101%', '-1%', '12.5%', '1e1%', '1%%', '60% MB']) {
    assert.throws(() => parseValue(size, value), RangeError);
    assert.throws(() => validateValue(size, value), RangeError);
  }
  assert.throws(() => parseValue({ ...size, key: 'bytes' }, '50%'), RangeError);
  assert.equal(stepValue(size, '60%', 1), '61%');
  assert.equal(stepValue(size, '60%', -10), '50%');
  assert.equal(stepValue(size, '1%', -1), '1%');
  assert.equal(stepValue(size, '99%', 10), '100%');
  const overrides = new Overrides();
  overrides.set({ type: 'all' }, 'max_size', '60%');
  overrides.set({ type: 'file', index: 1 }, 'max_size', '20%');
  assert.deepEqual(overrides.sessionConfig(schema), { all: { max_size: '60%' } });
  assert.deepEqual(overrides.fileConfig(schema, 1, 'images', 'svg'), { max_size: '20%' });
});

test('values display, parse, validate and step like ParamDef', () => {
  const s = normalizeSchema(JSON_SCHEMA);
  const intensity = s.common[0];
  const maxSize = s.common[1];
  const dpi = s.group('docs').params[0];
  const ids = s.codec('svg').params[1];

  assert.equal(displayValue(intensity, 1), 'Balanced');
  assert.equal(displayValue(maxSize, null), 'Off');
  assert.equal(displayValue(maxSize, 2_000_000), '2 MB');
  assert.equal(displayValue(dpi, 150), '150');
  assert.equal(displayValue(ids, true), 'On');

  assert.equal(parseValue(intensity, ' Aggressive '), 2);
  assert.throws(() => parseValue(intensity, 'extreme'), RangeError);
  assert.equal(parseValue(maxSize, '1.5 MB'), 1_500_000);
  assert.equal(parseValue(maxSize, 'off'), null);
  assert.equal(parseValue(dpi, '1000'), 600);
  assert.equal(parseValue(dpi, '149.6'), 150);
  assert.throws(() => parseValue(dpi, '1000', { editing: true }), /whole number from 36 to 600/);
  assert.throws(() => parseValue(dpi, '149.6', { editing: true }), /whole number/);
  assert.equal(parseValue(dpi, '600', { editing: true }), 600);
  assert.throws(() => parseValue(dpi, 'abc'), RangeError);
  assert.equal(parseValue(ids, 'off'), false);
  assert.throws(() => validateValue(intensity, 7), RangeError);

  assert.equal(stepValue(intensity, 2, 1), 0);
  assert.equal(stepValue(intensity, 0, -1), 2);
  assert.equal(stepValue(dpi, 150, 5), 155);
  assert.equal(stepValue(dpi, 598, 5), 600);
  assert.equal(stepValue(maxSize, 1_000_000, 1), 2_000_000);
  assert.equal(stepValue(ids, true, 1), false);

  assert.equal(wireValue(intensity, 2), 'aggressive');
  assert.equal(wireValue(maxSize, null), 'off');
  assert.equal(wireValue(maxSize, 2_000_000), '2000000');
  assert.equal(wireValue(ids, false), 'off');
});

test('overrides resolve file → codec → group → all → default', () => {
  const s = normalizeSchema(JSON_SCHEMA);
  const intensity = s.common[0];
  const o = new Overrides();
  const file = { type: 'file', index: 3, group: 'images', codec: 'svg' };
  const group = { type: 'group', group: 'images' };
  assert.equal(o.effective(intensity, file), 1);
  o.set({ type: 'all' }, 'intensity', 0);
  assert.equal(o.effective(intensity, file), 0);
  o.set(group, 'intensity', 2);
  assert.equal(o.effective(intensity, file), 2);
  assert.equal(o.effective(intensity, group), 2);
  assert.equal(o.effective(intensity, { type: 'all' }), 0);
  o.set({ type: 'codec', codec: 'svg' }, 'intensity', 1);
  assert.equal(o.effective(intensity, file), 1);
  assert.equal(o.effective(intensity, group), 2, 'a group scope never sees codec overrides');
  o.set(file, 'intensity', 0);
  assert.equal(o.effective(intensity, file), 0);
  assert.ok(o.isExplicit(file, 'intensity'));
  assert.ok(!o.isExplicit(group, 'max_size'));

  assert.deepEqual(o.sessionConfig(s), { all: { intensity: 'lossless' }, images: { intensity: 'aggressive' }, svg: { intensity: 'balanced' } });
  assert.deepEqual(o.fileConfig(s, 3, 'images', 'svg'), { intensity: 'lossless' });
  assert.equal(o.fileConfig(s, 4, 'images', 'svg'), null);

  const copy = o.clone();
  o.clear(file);
  assert.equal(o.effective(intensity, file), 1);
  assert.equal(copy.effective(intensity, file), 0);
  o.clear(group);
  assert.ok(!o.hasAny(group));
});

test('structure spring settles without visible overshoot', () => {
  const s = new Spring(0, STRUCTURE).to(100);
  let peak = 0;
  let t = 0;
  while (s.step(1 / 120)) {
    peak = Math.max(peak, s.value);
    t += 1 / 120;
    assert.ok(t < 2, 'settles within 2 s');
  }
  assert.equal(s.value, 100);
  assert.ok(peak <= 100.1, `overshoot ${peak}`);
  assert.ok(t > 0.15 && t < 0.8, `settle time ${t}`);
});

test('tweens ease and stagger caps at 200 ms', () => {
  const tw = new Tween(0).set(1, 0, 100);
  assert.equal(tw.sample(0), 0);
  assert.ok(tw.sample(50) > 0.9, 'ease-out quint front-loads');
  assert.equal(tw.sample(100), 1);
  // Setting the reached target again every frame must not restart the tween (idle = 0 frames).
  tw.set(1, 200, 100);
  assert.equal(tw.active(250), false);
  assert.equal(tw.sample(250), 1);
  tw.set(0, 300, 100);
  tw.set(0, 350, 100);
  assert.ok(tw.active(380) && tw.sample(400) === 0, 'retargeting mid-flight keeps the running ease');
  assert.equal(staggerDelay(3, 10), 24);
  assert.equal(staggerDelay(99, 100), 200);
  assert.equal(staggerDelay(0, 1), 0);
});

test('a codec scope shows common, codec and group parameters and sets group ones', () => {
  const s = normalizeSchema(JSON_SCHEMA);
  const keys = s.paramsFor({ type: 'codec', codec: 'svg' }).map((e) => e.param.key);
  assert.deepEqual(keys, ['intensity', 'max_size', 'metadata', 'precision', 'minify_ids', 'format']);
  const o = new Overrides();
  const svg = { type: 'codec', codec: 'svg', group: 'images' };
  const format = s.group('images').params.find((p) => p.key === 'format');
  o.set(svg, 'format', 1);
  assert.equal(o.effective(format, { type: 'file', index: 0, group: 'images', codec: 'svg' }), 1);
  assert.equal(o.effective(format, { type: 'group', group: 'images' }), format.defaultValue);
  assert.deepEqual(Object.keys(o.sessionConfig(s).svg), ['format'], 'the group parameter travels at codec scope');
});
