#!/usr/bin/env node
// Browser regression for staged settings and result retrieval. Run with node test/probe/settings.mjs.
import assert from 'node:assert/strict';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { findBrowser, launch, sleep } from './cdp.mjs';
import { ScriptedSession, startMockServer } from './mock-server.mjs';

const webRoot = fileURLToPath(new URL('../../', import.meta.url));
const fontsDir = path.resolve(webRoot, '../../..', 'assets/fonts');
const files = await mkdtemp(path.join(os.tmpdir(), 'lighter-download-'));
const uploads = [];
const applies = [];
let fail = false;
const options = ['Lossless', 'Balanced', 'Aggressive'];
const schema = {
  properties: {
    all: { 'x-lighter-scope': 'all', properties: {
      intensity: { title: 'INTENSITY', enum: options, default: 'Balanced' },
      max_size: { title: 'MAX SIZE', type: ['integer', 'null'], default: null, 'x-lighter-kind': 'byte_size' },
      metadata: { title: 'METADATA', enum: ['Strip', 'Keep'] },
    } },
    images: { 'x-lighter-scope': 'group', 'x-lighter-index': 0, title: 'Images', properties: {
      resize: { title: 'Resize', enum: ['Off', 'Percent', 'Fit', 'Crop'] },
      resize_percent: { title: 'Scale', type: 'integer', default: 60 },
      resize_width: { title: 'Width', type: 'integer', default: 1920, minimum: 1, maximum: 16384 },
      resize_height: { title: 'Height', type: 'integer', default: 1080 },
      smaller_only: { title: 'Smaller only', type: 'boolean', default: true },
    } },
    video: { 'x-lighter-scope': 'group', 'x-lighter-index': 2, title: 'Video', properties: {
      trim_start: { title: 'Trim start', type: 'number', default: 0, minimum: 0, maximum: 31536000, multipleOf: 0.1, 'x-lighter-unit': 's' },
      trim_end: { title: 'Trim end', type: 'number', default: 0, minimum: 0, maximum: 31536000, multipleOf: 0.1, 'x-lighter-unit': 's' },
    } },
    jpg: { 'x-lighter-scope': 'codec', 'x-lighter-group': 'images', 'x-lighter-extensions': ['jpg'], properties: {} },
    webp: { 'x-lighter-scope': 'codec', 'x-lighter-group': 'images', 'x-lighter-extensions': ['webp'], properties: {} },
  },
};

async function handleApi(req, res, route, json) {
  if (route === '/api/v1/schema') json(res, 200, schema);
  else if (route === '/api/v1/compress' || route.endsWith('/apply')) {
    const body = [];
    for await (const chunk of req) body.push(chunk);
    const payload = Buffer.concat(body).toString();
    if (route.endsWith('/apply')) {
      applies.push(JSON.parse(payload));
      json(res, fail ? 422 : 202, fail ? { error: 'Rejected' } : { files: 1 });
    } else {
      uploads.push(payload);
      if (fail) json(res, 422, { error: 'Rejected' });
      else {
        res.writeHead(200, { 'Content-Disposition': 'attachment; filename="photo.lighter.webp"', 'X-Lighter-Result': 'done', 'X-Lighter-Original-Bytes': '8' });
        res.end('local result');
      }
    }
  } else if (route.endsWith('/files/0')) {
    res.writeHead(200, { 'Content-Disposition': 'attachment; filename="file-0000000.webp"' });
    res.end('server result');
  } else return false;
  return true;
}

const mock = await startMockServer({ webRoot, fontsDir, handleApi });
let browser;
const errors = [];
try {
  browser = await launch(findBrowser(), ['--disable-gpu']);
  await browser.send('Browser.setDownloadBehavior', { behavior: 'allow', downloadPath: files });
  await checkSingle();
  for (const count of [2, 101]) await checkSession(count);
  assert.deepEqual(errors, []);
  console.log('Browser settings and downloads passed');
} finally {
  await browser?.close();
  await mock.close();
  await rm(files, { recursive: true, force: true });
}

async function open(id) {
  const page = await browser.newPage();
  page.errors = page.collectErrors();
  await page.send('Page.enable');
  await page.send('Runtime.enable');
  await page.send('Emulation.setDeviceMetricsOverride', { width: 1280, height: 800, mobile: false, deviceScaleFactor: 1 });
  await page.send('Emulation.setEmulatedMedia', { features: [{ name: 'prefers-reduced-motion', value: 'reduce' }] });
  const seed = id ? `sessionStorage.setItem('lighter.sessions', '["${id}"]');` : '';
  await page.send('Page.addScriptToEvaluateOnNewDocument', {
    source: `${seed}
      window.$ = (selector) => document.querySelector(selector);
      window.key = (target, key, extras) => $(target).dispatchEvent(new KeyboardEvent('keydown', { key, bubbles: true, ...extras }));
      window.pick = () => {
        const transfer = new DataTransfer();
        transfer.items.add(new File(['a photo for this browser test'], 'photo.jpg', { type: 'image/jpeg' }));
        $('#picker').files = transfer.files;
        $('#picker').dispatchEvent(new Event('change'));
      };`,
  });
  await page.send('Page.navigate', { url: mock.url });
  await page.waitFor('document.documentElement.dataset.renderer');
  return page;
}

async function downloaded(name, expected) {
  for (let n = 0; n < 100; n += 1) {
    const body = await readFile(path.join(files, name), 'utf8').catch(() => null);
    if (body === expected) return;
    await sleep(50);
  }
  assert.fail('No matching download for ' + name);
}

async function checkTip(page, name, expected) {
  const button = `.c-${name}`;
  const tip = `#c-${name}-tip`;
  const point = await page.eval(`(() => {
    const box = $('${button}').getBoundingClientRect();
    return { x: box.x + box.width / 2, y: box.y + box.height / 2 };
  })()`);
  await page.send('Input.dispatchMouseEvent', { type: 'mouseMoved', ...point });
  await page.waitFor(`!$('${tip}').hidden`);
  assert.match(await page.eval(`$('${tip}').textContent`), expected);
  assert.equal(await page.eval(`(() => {
    const box = $('${tip}').getBoundingClientRect();
    return box.left >= 0 && box.right <= innerWidth && box.top >= 0 && box.bottom <= innerHeight;
  })()`), true, `${name} help must fit on screen`);
  await page.send('Input.dispatchMouseEvent', { type: 'mouseMoved', x: 0, y: 0 });
  await page.waitFor(`$('${tip}').hidden`);
}

async function checkSingle() {
  const page = await open();
  assert.equal(await page.eval("$('#add-files').hidden"), true);
  await page.eval('pick()');
  await page.waitFor(`$('#download').textContent.includes('photo.lighter.webp')`);
  assert.equal(await page.eval(`(() => {
    let opened = false;
    $('#picker').addEventListener('click', e => { opened = true; e.preventDefault(); }, { once: true });
    $('#add-files').click();
    return opened && !$('#add-files').hidden;
  })()`), true);
  assert.match(await page.eval(`$('#live').textContent`), /\+50%/);
  await page.eval(`key('#files','Home')`);
  await page.waitFor(`$('[data-key=result] .text')?.textContent === 'photo.lighter.webp'`);
  await page.eval(`$('.c-download').click()`);
  await downloaded('photo.lighter.webp', 'local result');
  assert.equal(await page.eval(`$('.c-reset').getAttribute('aria-disabled')`), 'true');
  await checkTip(page, 'reset', /already uses the session settings/);
  await page.eval(`$('.c-download').focus()`);
  await page.send('Input.dispatchKeyEvent', { type: 'keyDown', key: 'Tab', windowsVirtualKeyCode: 9, modifiers: 8 });
  await page.send('Input.dispatchKeyEvent', { type: 'keyUp', key: 'Tab', windowsVirtualKeyCode: 9, modifiers: 8 });
  await page.waitFor(`document.activeElement === $('.c-reset') && !$('#c-reset-tip').hidden`);
  await page.eval(`$('.c-reset').click(); key('.c-reset','Escape')`);
  assert.equal(await page.eval(`$('#c-reset-tip').hidden && $('.c-actions').hidden && !$('#compartment').inert`), true);
  const layout = () => page.eval(`[...document.querySelectorAll('.c-prow .param')].map(p => {
    const box = p.getBoundingClientRect();
    return [p.dataset.key, box.x, box.y, box.width, box.height].map(n => typeof n === 'number' ? Math.round(n) : n);
  })`);
  const baseline = await layout();
  assert.ok(baseline.find(([key]) => key === 'resize_width'));
  assert.equal(await page.eval(`$('[data-key=resize_width] .value').disabled`), true);
  assert.equal(await page.eval(`$('[data-key=resize_percent] .value').disabled`), true);
  await page.eval(`$('[data-key=resize] .value').click()`);
  assert.equal(await page.eval(`!$('[data-key=resize_percent] .value').disabled && !$('[data-key=smaller_only] .value').disabled`), true);
  await checkTip(page, 'reset', /Clear this file’s overrides/);
  await checkTip(page, 'discard', /Undo all pending settings changes/);
  await checkTip(page, 'apply', /Apply to 1 file.*Scale 60%.*Smaller only.*Balanced/);
  assert.deepEqual(await layout(), baseline);
  await page.eval(`$('[data-key=resize] .value').click()`);
  assert.equal(await page.eval(`!$('[data-key=resize_width] .value').disabled && !$('[data-key=resize_height] .value').disabled && $('[data-key=resize_percent] .value').disabled`), true);
  assert.deepEqual(await layout(), baseline);
  await page.eval(`$('[data-key=resize] .value').click()`);
  assert.deepEqual(await layout(), baseline);
  await page.eval(`$('.c-reset').click()`);
  assert.equal(await page.eval(`$('.c-actions').hidden && $('[data-key=resize] .text').textContent === 'Off'`), true);
  await page.eval(`[...document.querySelectorAll('.resolution')].find(b => b.textContent === '720p').click()`);
  await checkTip(page, 'apply', /Fit 1280 × 720 px/);
  await page.eval(`$('[data-key=resize_width] .value').click(); $('.edit').value = '99999'; key('.edit', 'Enter')`);
  assert.equal(await page.eval(`$('.edit').getAttribute('aria-invalid')`), 'true');
  await page.eval(`$('.edit').value = '820.5'; key('.edit', 'Enter')`);
  assert.equal(await page.eval(`$('.edit').getAttribute('aria-invalid')`), 'true');
  await page.eval(`$('.edit').value = '820'; key('.edit', 'Enter')`);
  await checkTip(page, 'apply', /Fit 820 × 720 px/);
  assert.deepEqual(await layout(), baseline);
  await page.eval(`[...document.querySelectorAll('.resolution')].find(b => b.textContent === 'Portrait').click()`);
  await checkTip(page, 'apply', /Crop 1080 × 1920 px/);
  assert.deepEqual(await layout(), baseline);
  await page.eval(`$('.c-discard').click()`);
  await page.eval(`$('#p-smaller_only-label').click()`);
  assert.match(await page.eval(`$('.c-guide').textContent`), /100%.*Crop.*smaller/);
  await page.eval(`$('#p-metadata-label').click()`);
  assert.match(await page.eval(`$('.c-guide').textContent`), /Strip.*Keep/);
  await page.eval(`$('#p-resize_width-label').click()`);
  assert.match(await page.eval(`$('.c-guide').textContent`), /pixels.*Fit.*Crop/);
  await page.eval(`$('#p-intensity-label').click()`);
  assert.match(await page.eval(`$('.c-guide').textContent`), /Lossless.*Balanced.*Aggressive/);
  await page.eval(`$('#p-max_size-label').click()`);
  assert.match(await page.eval(`$('.c-guide').textContent`), /1% to 100%.*exceed.*Lossless/);
  await page.waitFor(`$('.c-guide').getBoundingClientRect().bottom <= $('#compartment').getBoundingClientRect().bottom`);
  const { x, y } = await page.eval(`new Promise((resolve) => {
    const el = $('[data-key=max_size] .value');
    let prev = null;
    const check = () => {
      const box = el.getBoundingClientRect();
      const cur = Math.round(box.x) + ',' + Math.round(box.y);
      if (cur === prev && box.width > 0 && box.height > 0) {
        resolve({ x: box.x + box.width / 2, y: box.y + box.height / 2 });
        return;
      }
      prev = cur;
      requestAnimationFrame(check);
    };
    requestAnimationFrame(check);
  })`);
  await page.send('Input.dispatchMouseEvent', { type: 'mousePressed', x, y, button: 'left', buttons: 1, clickCount: 1 });
  for (const dx of [15, 35, 55]) {
    await page.send('Input.dispatchMouseEvent', { type: 'mouseMoved', x: x + dx, y, button: 'left', buttons: 1 });
  }
  await sleep(350);
  await page.send('Input.dispatchMouseEvent', { type: 'mouseReleased', x: x + 55, y, button: 'left' });
  await page.waitFor(`!$('.c-actions').hidden`);
  await sleep(350);
  assert.equal(uploads.length, 1, 'scrubbing must not submit');
  await page.eval(`$('.c-discard').click()`);
  await page.eval(`$('[data-key=max_size] .value').click(); $('.edit').value = '2 MB'; key('.edit', 'Enter')`);
  await sleep(350);
  assert.equal(uploads.length, 1, 'typing must not submit');
  assert.equal(await page.eval(`$('.c-apply').textContent`), 'Apply · 1 file');
  await page.eval(`$('.c-discard').click()`);
  assert.equal(await page.eval(`$('.c-actions').hidden`), true);
  await page.eval(`$('[data-key=max_size] .value').click(); $('.edit').value = '105%'; key('.edit', 'Enter')`);
  assert.equal(await page.eval(`$('.edit').getAttribute('aria-invalid')`), 'true');
  await page.eval(`$('.edit').value = '59%'; key('.edit', 'Enter'); key('[data-key=max_size] .value', 'ArrowUp')`);
  assert.equal(await page.eval(`$('[data-key=max_size] .text').textContent`), '60%');
  assert.equal(uploads.length, 1, 'editing a percentage must wait for Apply');
  await page.eval(`$('[data-key=intensity] .value').click(); key('#files','Escape'); key('#files','Home')`);
  assert.equal(await page.eval(`$('.c-actions').hidden`), false, 'closing keeps the draft');
  fail = true;
  await page.eval(`$('.c-apply').click()`);
  await page.waitFor(`$('.c-apply').getAttribute('aria-disabled') === 'false' && $('#live').textContent.includes('Rejected')`);
  assert.equal(await page.eval(`$('.c-download').hidden || $('.c-actions').hidden`), false, 'failed retry keeps result and draft');
  fail = false;
  await page.eval(`$('.c-apply').click()`);
  await page.waitFor(`$('.c-actions').hidden`);
  assert.equal(uploads.length, 3);
  assert.match(uploads[2], /"intensity":"aggressive"/);
  assert.match(uploads[2], /"max_size":"60%"/);
  assert.equal(await page.eval(`(() => {
    const plus = $('.use-result');
    const label = $('.result-line .text');
    const a = plus.getBoundingClientRect(), b = label.getBoundingClientRect();
    return a.width >= 44 && a.height >= 44 && Math.abs((a.top + a.bottom) - (b.top + b.bottom)) < 2
      && parseFloat(getComputedStyle(plus).fontSize) <= parseFloat(getComputedStyle(label).fontSize);
  })()`), true, 'the smaller + stays centered beside the result with a full touch target');
  await page.eval(`$('.use-result').click()`);
  await page.waitFor(`$('.c-title').getAttribute('aria-label')?.endsWith('photo.lighter.webp')`);
  assert.equal(uploads.length, 3, 'the result stays local until Apply');
  assert.equal(await page.eval(`$('[data-key=result] .label').textContent`), 'Ready');
  await page.eval(`key('#files','Home')`);
  await page.waitFor(`$('.use-result')`);
  await page.eval(`$('.use-result').click()`);
  assert.equal(await page.eval(`$('#files').getAttribute('aria-label')`), '2 files');
  await page.eval(`[...document.querySelectorAll('.resolution')].find(b => b.textContent === 'Square').click()`);
  await checkTip(page, 'apply', /Apply to 1 file.*Crop 1080 × 1080 px/);
  await page.eval(`$('.c-apply').click()`);
  await page.waitFor(`$('.c-actions').hidden`);
  assert.equal(uploads.length, 4, 'only the reused result is submitted');
  assert.match(uploads[3], /photo\.lighter\.webp/);
  assert.match(uploads[3], /local result/);
  assert.match(uploads[3], /"resize":"crop"/);
  await page.eval(`$('#gear').click(); [...document.querySelectorAll('.tab')].find(t => t.textContent === 'Video').click()`);
  assert.equal(await page.eval(`$('[data-key=trim_start] .text').textContent`), 'Off');
  await page.eval(`key('[data-key=trim_start] .value', 'ArrowUp')`);
  assert.match(await page.eval(`$('.c-guide').textContent`), /omit subtitles/);
  errors.push(...page.errors);
  await page.close();
}

async function checkSession(count) {
  const session = new ScriptedSession({ id: 'settings-' + count, count });
  session.finish();
  mock.session = session;
  const page = await open(session.id);
  await page.waitFor(`$('#slab').classList.contains('has-files')`);
  const point = await page.eval(`(() => {
    const box = $('#stage').getBoundingClientRect();
    return { x: box.left + box.width * 0.25, y: box.top + box.height * 0.4 };
  })()`);
  await page.send('Input.dispatchMouseEvent', { type: 'mouseMoved', ...point });
  await page.waitFor(`!$('.hover-frame').hidden`);
  assert.equal(await page.eval(`document.querySelectorAll('.hover-frame').length`), 1);
  assert.equal(await page.eval(`getComputedStyle($('.hover-frame')).pointerEvents`), 'none');
  assert.equal(await page.eval(`$('.sel-frame').classList.contains('on')`), false, 'hover does not select a file');
  await page.send('Input.dispatchMouseEvent', { type: 'mouseMoved', x: 0, y: 0 });
  await page.waitFor(`$('.hover-frame').hidden`);
  await page.eval(`key('#files', 'Home')`);
  await page.waitFor(`$('[data-key=result] .text')?.textContent === 'file-0000000.webp'`);
  if (count === 2) {
    await page.eval(`$('[data-key=result] button').click()`);
    await downloaded('file-0000000.webp', 'server result');
    const before = uploads.length;
    await page.eval(`$('.use-result').click(); $('.use-result')?.click()`);
    await page.waitFor(`$('[data-key=result] .label')?.textContent === 'Ready'`);
    assert.equal(await page.eval(`$('#files').getAttribute('aria-label')`), '3 files');
    assert.equal(uploads.length, before, 'a server result can be reused without another upload');
    await page.eval(`key('#files', 'Delete'); key('#files', 'Home')`);
    await page.waitFor(`$('[data-key=result] .text')?.textContent === 'file-0000000.webp'`);
  }
  const start = applies.length;
  await page.eval(`$('[data-key=intensity] .value').click(); key('#files', 'Delete'); key('#files', 'z', { ctrlKey: true }); key('#files', 'Home')`);
  assert.equal(await page.eval(`$('.c-apply').textContent`), 'Apply · 1 file', 'undo restores the draft on its own file');
  await page.eval(`$('#gear').click(); $('[data-key=max_size] .value').click(); $('.edit').value = '60%'; key('.edit', 'Enter')`);
  await sleep(350);
  assert.equal(applies.length, start, 'edits must not submit');
  assert.equal(await page.eval(`$('#compartment').scrollHeight <= $('#compartment').clientHeight`), true);
  assert.equal(await page.eval(`$('.c-apply').textContent`), `Apply · ${count} files`);
  await page.send('Emulation.setDeviceMetricsOverride', { width: 360, height: 740, mobile: true, deviceScaleFactor: 2 });
  await sleep(150);
  assert.equal(await page.eval(`$('#compartment').scrollWidth <= $('#compartment').clientWidth`), true);
  assert.equal(await page.eval(`$('.c-params').offsetWidth`), 320);
  await checkTip(page, 'reset', /Reset the All tab to defaults/);
  await page.eval(`$('.c-reset').click()`);
  assert.equal(await page.eval(`$('.c-apply').textContent`), 'Apply · 1 file', 'resetting All preserves the file override');
  await checkTip(page, 'reset', /already uses the defaults/);
  await page.eval(`$('[data-key=max_size] .value').click(); $('.edit').value = '60%'; key('.edit', 'Enter')`);
  await page.eval(`$('.c-apply').click()`);
  await page.waitFor(`$('.c-actions').hidden`);
  assert.equal(applies.length, start + 1);
  assert.equal(applies[start].overrides[0].intensity, 'aggressive');
  assert.equal(applies[start].config.all.max_size, '60%');
  errors.push(...page.errors);
  await page.close();
}
