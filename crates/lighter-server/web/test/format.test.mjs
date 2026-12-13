import { test } from 'node:test';
import assert from 'node:assert/strict';

import {
  formatBytes,
  formatBytesCompact,
  formatCount,
  formatCountShort,
  formatFiles,
  formatPercent,
  formatSavings,
  formatTransition,
  truncateMiddle,
  truncateMiddleChars,
  parseBytes,
  savingsPercent,
  stepBytes,
} from '../js/format.js';

// Expected strings are the ones lighter_plugin_sdk::bytesize's tests assert, so the mirror and
// the Rust surfaces print the same text.
test('sizes match the reference renders and the Rust formatter', () => {
  assert.equal(formatBytes(18_400_000), '18.4 MB');
  assert.equal(formatBytes(2_100_000), '2.1 MB');
  assert.equal(formatBytes(412_600_000_000), '412.6 GB');
  assert.equal(formatBytes(42_000_000), '42.0 MB');
  assert.equal(formatBytes(512), '512 B');
  assert.equal(formatBytes(0), '0 B');
  assert.equal(formatBytes(999_960), '1.0 MB');
  assert.equal(formatBytes(999_949), '999.9 KB');
  assert.equal(formatBytes(5e15), '5000.0 TB');
  assert.equal(formatBytesCompact(2_000_000), '2 MB');
  assert.equal(formatBytesCompact(1_500_000), '1.5 MB');
  assert.equal(formatBytesCompact(800), '800 B');
});

test('exact ties round to even like Rust {:.1}', () => {
  assert.equal(formatBytes(1250), '1.2 KB');
  assert.equal(formatBytes(1750), '1.8 KB');
  assert.equal(formatBytes(1350), '1.4 KB'); // 1.35 is not exact in binary: rounds as stored
  assert.equal(formatCountShort(1250), '1.2k');
});

test('transitions and savings', () => {
  assert.equal(formatTransition(18_400_000, 2_100_000), '18.4 MB → 2.1 MB');
  assert.equal(formatTransition(2_100_000, 900_000), '2.1 MB → 900.0 KB');
  assert.equal(formatSavings(18_400_000, 2_100_000), '−89%');
  assert.equal(formatSavings(100, 100), '0%');
  assert.equal(savingsPercent(100, 150), 0);
  assert.equal(savingsPercent(0, 0), 0);
  assert.equal(savingsPercent(1000, 0), 100);
  assert.equal(formatPercent(88), '−88%');
  assert.equal(formatPercent(0), '0%');
});

test('counts', () => {
  assert.equal(formatCountShort(4210), '4.2k');
  assert.equal(formatCountShort(1840), '1.8k');
  assert.equal(formatCountShort(920), '920');
  assert.equal(formatCountShort(1000), '1k');
  assert.equal(formatCountShort(12_400), '12k');
  assert.equal(formatCountShort(1_200_000), '1.2M');
  assert.equal(formatCountShort(1_000_000), '1M');
  assert.equal(formatCount(1_000_000), '1,000,000');
  assert.equal(formatCount(4210), '4,210');
  assert.equal(formatCount(999), '999');
  assert.equal(formatFiles(1), '1 file');
  assert.equal(formatFiles(24), '24 files');
});

test('parseBytes accepts what the compartment promises', () => {
  assert.equal(parseBytes('2MB'), 2_000_000);
  assert.equal(parseBytes('1.5 mb'), 1_500_000);
  assert.equal(parseBytes('500k'), 500_000);
  assert.equal(parseBytes('1MiB'), 1_048_576);
  assert.equal(parseBytes('1000'), 1000);
  assert.equal(parseBytes('1_000'), 1000);
  assert.equal(parseBytes('off'), null);
  assert.equal(parseBytes(''), null);
  assert.equal(parseBytes('0'), null);
  assert.throws(() => parseBytes('12 parsecs'), RangeError);
  assert.throws(() => parseBytes('-5MB'), RangeError);
  assert.throws(() => parseBytes('.'), RangeError);
  assert.throws(() => parseBytes('MB'), RangeError);
});

test('byte sizes scrub along 1-2-5 and fall off the bottom', () => {
  assert.equal(stepBytes(1_000_000, 1), 2_000_000);
  assert.equal(stepBytes(2_000_000, 1), 5_000_000);
  assert.equal(stepBytes(5_000_000, 1), 10_000_000);
  assert.equal(stepBytes(1_000_000, -1), 500_000);
  assert.equal(stepBytes(1_500_000, 1), 2_000_000);
  assert.equal(stepBytes(1_500_000, -1), 1_000_000);
  assert.equal(stepBytes(null, 1), 1_000_000);
  assert.equal(stepBytes(null, -1), null);
  assert.equal(stepBytes(10_000, -1), null);
  assert.equal(stepBytes(5_000, 1), 10_000);
  assert.equal(stepBytes(50_000_000_000, 3), 50_000_000_000);
  assert.equal(stepBytes(2_000_000, 0), 2_000_000);
});

test('middle truncation keeps the extension, as the desktop does', () => {
  assert.equal(truncateMiddleChars('studio_hero_final.png', 10), 'stud…al.png');
  assert.equal(truncateMiddleChars('a.png', 10), 'a.png');
  assert.equal(truncateMiddleChars('名前の長いファイル名.jpeg', 7), '…ル名.jpeg', 'counts code points');
  const mono = (s) => Array.from(s).length * 7;
  assert.equal(truncateMiddle('studio_hero.png', 200, mono), 'studio_hero.png');
  assert.equal(truncateMiddle('studio_hero_final_v2.png', 91, mono), 'studio…v2.png');
  assert.equal(truncateMiddle('abc', 7, mono), '…');
  assert.equal(truncateMiddle('abc', 6, mono), '');
});
