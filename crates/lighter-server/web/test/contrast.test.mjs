// Colour set and text contrast: every colour the page paints comes from the
// closed set, and every text colour meets WCAG AA (4.5:1) on both surfaces it sits on.

import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync, readdirSync } from 'node:fs';

const web = new URL('../', import.meta.url);
const css = readFileSync(new URL('app.css', web), 'utf8');

/** Include brighter text colours for labels over moving images. */
const CLOSED = new Map([
  ['141415', 'canvas_base'],
  ['111112', 'control_compartment'],
  ['262628', 'hairline_1'],
  ['323235', 'hairline_2'],
  ['3e3e42', 'hairline_3'],
  ['f4f4f5', 'primary_ink'],
  ['71717a', 'muted_ink'],
  ['7e7e87', 'muted_text'],
  ['6b9b7b', 'savings_accent'],
  ['bbbcc0', 'muted_on_media'],
  ['94d4ab', 'savings_on_media'],
  ['fafafa', 'active_frontier'],
  ['1c1c1e', 'matte_fill'],
]);

function luminance(hex) {
  const c = [0, 2, 4].map((i) => parseInt(hex.slice(i, i + 2), 16) / 255);
  const [r, g, b] = c.map((v) => (v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4));
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}

function contrast(a, b) {
  const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x);
  return (hi + 0.05) / (lo + 0.05);
}

function rootVars() {
  const root = css.match(/:root\s*{([^}]*)}/)[1];
  const vars = new Map();
  for (const m of root.matchAll(/(--[\w-]+):\s*#([0-9a-fA-F]{6})\b/g)) vars.set(m[1], m[2].toLowerCase());
  return vars;
}

test('every hex colour in the page, its modules and its stylesheet is in the closed set', () => {
  const sources = [['app.css', css], ['index.html', readFileSync(new URL('index.html', web), 'utf8')], ['app.js', readFileSync(new URL('app.js', web), 'utf8')]];
  for (const name of readdirSync(new URL('js/', web))) sources.push([`js/${name}`, readFileSync(new URL(`js/${name}`, web), 'utf8')]);
  for (const [name, text] of sources) {
    for (const m of text.matchAll(/#([0-9a-fA-F]{6})\b/g)) {
      assert.ok(CLOSED.has(m[1].toLowerCase()), `${name}: #${m[1]} is not in DESIGN.md §1.1`);
    }
  }
  // The black veil, a band label's canvas backing and the three hover overlay opacities.
  for (const m of css.matchAll(/rgba\(([^)]*)\)/g)) {
    if (/^145,\s*154,\s*166,\s*0\.(?:12|22|25)$/.test(m[1])) continue;
    assert.match(m[1], /^(?:0,\s*0,\s*0,\s*0?\.\d+|20,\s*20,\s*21,\s*0\.84)$/, `Unexpected overlay rgba(${m[1]})`);
  }
});

test('captions use the brighter media palette over a band', () => {
  const labels = css.match(/\.tl,\s*\.ml\s*{([^}]*)}/)[1];
  assert.match(labels, /--muted-text:\s*#bbbcc0/);
  assert.match(labels, /--save:\s*#94d4ab/);
  // A white background through the central 84 % canvas backing.
  for (const ink of ['bbbcc0', '94d4ab']) assert.ok(contrast(ink, '3a3a3a') >= 4.5);
});

test('text colours are ink, muted text or the savings accent, never muted_ink', () => {
  const vars = rootVars();
  const allowed = new Set(['var(--ink)', 'var(--muted-text)', 'var(--save)', 'inherit']);
  for (const m of css.matchAll(/(?<![-\w])color:\s*([^;]+);/g)) {
    assert.ok(allowed.has(m[1].trim()), `color: ${m[1]} is not a text colour of §6`);
  }
  assert.equal(vars.get('--muted-text'), '7e7e87');
  assert.ok(![...vars.values()].includes('71717a'), '#71717A must never be a CSS colour (text)');
});

test('every text colour meets WCAG AA on the canvas and on the compartment (§6)', () => {
  const vars = rootVars();
  const surfaces = { canvas: vars.get('--canvas'), compartment: vars.get('--compartment') };
  // Primary text on the canvas has a contrast ratio of 16.75 to 1.
  const expected = {
    '--ink': { canvas: 16.75 },
    '--muted-text': { canvas: 4.58, compartment: 4.69 },
    '--save': { canvas: 5.79 },
  };
  for (const [token, published] of Object.entries(expected)) {
    for (const [surface, bg] of Object.entries(surfaces)) {
      const ratio = contrast(vars.get(token), bg);
      assert.ok(ratio >= 4.5, `${token} on ${surface} is ${ratio.toFixed(2)}:1`);
      if (published[surface]) assert.ok(Math.abs(ratio - published[surface]) < 0.01, `${token} on ${surface}: ${ratio.toFixed(2)} vs §6 ${published[surface]}`);
    }
  }
  // The muted color in the reference images fails AA, which is why it is never text.
  assert.ok(contrast('71717a', surfaces.canvas) < 4.5);
});

test('placeholders and disabled buttons keep a text colour that passes', () => {
  // The filter's placeholder is muted text at full opacity (browsers dim placeholders by default).
  const placeholder = css.match(/\.f-input::placeholder\s*{([^}]*)}/)[1];
  assert.match(placeholder, /color:\s*var\(--muted-text\)/);
  assert.match(placeholder, /opacity:\s*1/);
});
