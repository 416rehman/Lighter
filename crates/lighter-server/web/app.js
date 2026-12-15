// Lighter web mirror: intake, uploads, the cell stream, downloads, auth, keyboard and the
// accessible overlay. Rendering lives in js/stage.js; this module only feeds it.

import { Api, AuthError, HttpError, clickDownload } from './js/api.js';
import { Stage } from './js/stage.js';
import { pastedInput } from './js/paste.js';
import { Session } from './js/session.js';
import { Compartment } from './js/compartment.js';
import { Overrides, normalizeSchema, extensionOf } from './js/schema.js';
import { pack, nameHash, stateOf, valueOf, groupOf, ACTIVE, DONE, FINAL, ERROR_VALUE } from './js/cells.js';
import { Spring, STRUCTURE } from './js/motion.js';
import { decodeImage, decodeVideo, decodeAudio, decodeFull, lumaFromRgba, screenPixels } from './js/preview.js';
import { formatBytes, formatFiles, formatCount, savingsPercent, formatChange, ARROW, DOT, ELLIPSIS } from './js/format.js';
import { TILE_LIMIT, chromeZones } from './js/layout.js';
import { History } from './js/history.js';
import { PAGE, viewMode, floatingSlab, floatingTop, floatingCompartmentRoom, pageSheetRoom, safeInsets, SLAB_MIN_H } from './js/viewport.js';

const IGNORED = new Set(['.ds_store', 'thumbs.db', 'desktop.ini']);
const SESSIONS_KEY = 'lighter.sessions';
const MESSAGE_MS = 2400;
const UI_TICK_MS = 250; // overlay text, download label and upload line refresh at most 4× a second
const PREVIEW_TIMEOUT_MS = 600;
const LOCAL_PREVIEW_GROUPS = new Set([0, 2, 3]); // images, video, audio: what a browser can decode
const KEYBOARD_CLEARANCE = 20; // px kept visible below a focused field over the on-screen keyboard
const THEME = { floating: '#1C1C1E', page: '#141415' };
const LABEL_ZONE = 45; // Keep labels below the first 45 px.
const PAGE_LINE = 26; // In Page mode, add 26 px to the top safe area.
const PAGE_TARGET = 44; // Page mode: × and gear targets
const CHROME_MIN_W = 160; // Hide the controls below 160 by 64 px.
const CHROME_MIN_H = 64;
const VISUAL_GROUPS = new Set([0, 2]); // Images and videos support the loupe.
const MAC = /Mac|iPhone|iPad/.test(navigator.userAgentData?.platform || navigator.platform || '');
const UNDO_KEY = MAC ? '⌘Z' : 'Ctrl+Z';

const $ = (id) => document.getElementById(id);
const dom = {
  slab: $('slab'),
  stage: $('stage'),
  labels: $('labels'),
  idle: $('idle'),
  title: $('title'),
  hint: $('hint'),
  auth: $('auth'),
  token: $('token'),
  authNote: $('auth-note'),
  files: $('files'),
  download: $('download'),
  filterBand: $('filter-band'),
  addFiles: $('add-files'),
  gear: $('gear'),
  upload: $('upload'),
  compartment: $('compartment'),
  live: $('live'),
  picker: $('picker'),
  folder: $('folder'),
  theme: document.querySelector('meta[name="theme-color"]'),
};

const reduced = matchMedia('(prefers-reduced-motion: reduce)');
/** Touch-first devices: Page mode, tap to browse, no folder affordance. */
const touchFirst = matchMedia('(hover: none) and (pointer: coarse)');
const hoverNone = matchMedia('(hover: none)');
const api = new Api();
let session = new Session();
let overrides = new Overrides(); // the draft displayed by the settings controls
let applied = overrides.clone(); // new uploads never pick up unconfirmed edits
let schema = normalizeSchema({});
let stage;
let compartment;
const history = new History(); // Clearing and deleting can both be undone.
let zoomed = false;
let filterOpen = false; // the filter row stays behind a FILE compartment opened from it
let filterCodec = null;
let loupe = null; // LoupeView, loaded on first use
let loupeWant = null; // the loupe being opened: { index } until its images decode
let heldMessage = ''; // Show pending messages once the loupe closes.
let qualityWorker = null;
const qualityJobs = new Map();
let mode = '';
let dragDepth = 0;
let safe = { top: 20, right: 20, bottom: 20, left: 20 };
let safeEnv = { top: 0, right: 0, bottom: 0, left: 0 }; // raw env(safe-area-inset-*), Page mode
let titleReset = 0;
let previewState = new Map(); // index → 'pending' | 'retry' | 'none' | 'done'

// ---- boot ---------------------------------------------------------------------------------

async function boot() {
  stage = new Stage({ el: dom.stage, canvas: $('canvas'), labels: dom.labels, session, onLayout: () => announceLayout() });
  stage.names = lookupNames;
  stage.onResize = updateZones;
  compartment = new Compartment({
    root: dom.compartment,
    schema,
    overrides,
    session,
    onResize: () => stage.invalidate(),
    onChange: settingsChanged,
    onApply: applySettings,
    onDiscard: discardSettings,
    onDownload: (index) => downloadFile(index),
    onUseResult: useResult,
    onClose: closeScope,
    onFilter: filterChanged,
    onPick: (index) => selectFile(index),
    motion: () => !reduced.matches,
  });
  compartment.copyLine = versionLine;
  stage.onLongPress = (hit, x) => {
    if (hit?.type !== 'file' || !isVisual(hit.index)) return false;
    openLoupe(hit.index, x);
    return true;
  };
  stage.onPressEnd = closeLoupe;
  wireInput();
  setIdleHint();
  sizeSlab();
  addEventListener('resize', sizeSlab);
  touchFirst.addEventListener('change', sizeSlab);
  hoverNone.addEventListener('change', setIdleHint);
  window.visualViewport?.addEventListener('resize', () => {
    sizeSlab();
    keyboardLift();
  });
  window.visualViewport?.addEventListener('scroll', keyboardLift);
  document.addEventListener('focusin', keyboardLift);
  document.addEventListener('focusout', () => requestAnimationFrame(keyboardLift));
  stage.animate(slabAnimator);
  document.fonts?.ready.then(() => {
    stage.fontsLoaded();
    compartment.relayout();
    updateZones();
  });
  session.subscribe(scheduleUi);
  attachRenderer();
  await loadSchema();
  loadAbout();
  reattach();
}

/** This build, for the About tab; asked once, after the token is known. */
async function loadAbout() {
  detectOs();
  try {
    compartment.about = await authed(() => api.about());
    if (compartment.open && compartment.scope.type === 'tabs' && compartment.scope.tab === 'about') compartment.render();
  } catch (err) {
    console.warn('about failed', err);
  }
}

let osName = navigator.userAgentData?.platform || navigator.platform || 'Web';

/** The OS with its release where the browser tells it (`Windows 11`, `macOS 15`). */
async function detectOs() {
  try {
    const ua = await navigator.userAgentData?.getHighEntropyValues?.(['platformVersion']);
    const major = parseInt(ua?.platformVersion, 10);
    if (!ua || !Number.isFinite(major)) return;
    // Windows reports its UniversalApiContract major: 13 and up is Windows 11, 1-10 Windows 10.
    if (ua.platform === 'Windows' && major > 0) osName = major >= 13 ? 'Windows 11' : 'Windows 10';
    else if (ua.platform === 'macOS') osName = `macOS ${major}`;
  } catch {
    // Without client hints the platform name stands alone.
  }
}

/** The line VERSION copies for bug reports: build, target, the browser's OS, GPU or CPU. */
function versionLine() {
  const a = compartment.about;
  const os = osName;
  const r = stage.renderer;
  const draw = r?.kind === 'webgpu' ? `GPU${r.adapterName ? ` ${r.adapterName}` : ''}` : 'CPU';
  return `Lighter ${a?.version ?? ''} ${DOT} ${a?.target ?? ''} ${DOT} ${os} (web mirror) ${DOT} ${draw}`;
}

/**
 * The picker offers what the server can compress; HEIC/HEIF by MIME type too, so phones hand over
 * their originals instead of converting them. Unknown codecs: any file.
 */
function setAccept() {
  if (!schema.knowsExtensions) {
    dom.picker.removeAttribute('accept');
    return;
  }
  const exts = [...schema.byExtension.keys()].map((e) => `.${e.replace(/^\./, '')}`);
  dom.picker.accept = [...new Set([...exts, 'image/heic', 'image/heif'])].join(',');
}

async function shaderSources() {
  const load = (name) => fetch(new URL(`./shaders/${name}.wgsl`, import.meta.url)).then((r) => {
    if (!r.ok) throw new Error(`shader ${name}: HTTP ${r.status}`);
    return r.text();
  });
  const [field, tiles, mosaic] = await Promise.all([load('field'), load('tiles'), load('mosaic')]);
  return { field, tiles, mosaic };
}

/** A fresh canvas: a canvas that once had a WebGPU context cannot give a 2D one. */
function freshCanvas() {
  const old = $('canvas');
  const c = document.createElement('canvas');
  c.id = 'canvas';
  c.setAttribute('aria-hidden', 'true');
  old.replaceWith(c);
  stage.canvas = c;
  return c;
}

/**
 * WebGPU when the browser has it, Canvas 2D otherwise. A lost device (driver reset, GPU
 * switch, sleep) gets one fresh WebGPU device; if that fails too the page stays on Canvas 2D.
 * Each renderer module loads only when it is chosen, so a page fetches one of the two.
 */
async function attachRenderer(retry = true) {
  const forced2d = new URLSearchParams(location.search).get('renderer') === '2d';
  let canvas = $('canvas');
  if (navigator.gpu && !forced2d) {
    try {
      const [{ GpuRenderer }, shaders] = await Promise.all([import('./js/render-gpu.js'), shaderSources()]);
      const gpu = await GpuRenderer.create(canvas, shaders);
      gpu.lost = (info) => {
        console.warn('WebGPU device lost:', info?.message || info?.reason || '');
        const fresh = freshCanvas();
        if (retry) attachRenderer(false);
        else attachCanvas(fresh);
      };
      setRenderer(gpu);
      return;
    } catch (err) {
      console.warn('WebGPU unavailable, using Canvas 2D:', err);
      // A canvas that had a WebGPU context cannot give a 2D one.
      canvas = freshCanvas();
    }
  }
  await attachCanvas(canvas);
}

async function attachCanvas(canvas) {
  const { CanvasRenderer } = await import('./js/render-2d.js');
  setRenderer(new CanvasRenderer(canvas));
}

function setRenderer(r) {
  stage.setRenderer(r);
  document.documentElement.dataset.renderer = r.kind;
}

async function loadSchema() {
  for (let attempt = 0; ; attempt += 1) {
    try {
      const doc = await api.schema();
      schema = normalizeSchema(doc);
      compartment.schema = schema;
      stage.setSchema(schema);
      setAccept();
      hideAuth();
      setIdleHint();
      return;
    } catch (err) {
      if (err instanceof AuthError) {
        await askToken();
        continue;
      }
      delete dom.hint.dataset.home;
      dom.hint.textContent = 'Server unreachable';
      await new Promise((r) => setTimeout(r, Math.min(8000, 500 * 2 ** attempt)));
    }
  }
}

// ---- auth ---------------------------------------------------------------------------------

let tokenWaiters = [];

/** Show the inline token field once; every caller waits for the same answer. */
function askToken() {
  return new Promise((resolve) => {
    tokenWaiters.push(resolve);
    if (!dom.auth.hidden) return;
    dom.stage.dataset.auth = 'true';
    dom.auth.hidden = false;
    dom.hint.hidden = true;
    dom.authNote.textContent = api.hasToken ? 'Token rejected' : '';
    // A rejected token is not kept for the next page load.
    api.setToken('');
    dom.token.value = '';
    stage.layoutTitle();
    dom.token.focus();
  });
}

function hideAuth() {
  dom.auth.hidden = true;
  dom.hint.hidden = false;
  delete dom.stage.dataset.auth;
  stage.layoutTitle();
}

function submitToken(e) {
  e.preventDefault();
  const value = dom.token.value.trim();
  if (!value) return;
  api.setToken(value);
  dom.authNote.textContent = '';
  hideAuth();
  const waiters = tokenWaiters;
  tokenWaiters = [];
  for (const w of waiters) w();
}

/** Run `fn`, asking for a token and retrying when the server answers 401. */
async function authed(fn) {
  for (;;) {
    try {
      return await fn();
    } catch (err) {
      if (!(err instanceof AuthError)) throw err;
      await askToken();
    }
  }
}

// ---- slab geometry ------------------------------------------------------------------------

const compartmentHeight = new Spring(0, STRUCTURE);
let slabWidth = 0;

/** Safe-area insets in CSS px, read from a probe that carries `env(safe-area-inset-*)`. */
function readSafeArea() {
  let probe = document.getElementById('safe-probe');
  if (!probe) {
    probe = document.createElement('div');
    probe.id = 'safe-probe';
    probe.setAttribute('aria-hidden', 'true');
    document.body.append(probe);
  }
  const cs = getComputedStyle(probe);
  return { top: parseFloat(cs.paddingTop) || 0, right: parseFloat(cs.paddingRight) || 0, bottom: parseFloat(cs.paddingBottom) || 0, left: parseFloat(cs.paddingLeft) || 0 };
}

/**
 * Floating vs Page, re-evaluated on every resize: Floating centres the 920 × 336 slab
 * with a shadow; Page makes the slab the page, keeps text inside the safe area and turns the
 * compartment into a bottom sheet.
 */
function sizeSlab() {
  const vw = document.documentElement.clientWidth;
  const vh = document.documentElement.clientHeight;
  const next = viewMode(vw, vh, touchFirst.matches);
  if (next !== mode) {
    mode = next;
    document.documentElement.dataset.mode = mode;
    dom.theme?.setAttribute('content', THEME[mode]);
  }
  const env = readSafeArea();
  safeEnv = mode === PAGE ? env : { top: 0, right: 0, bottom: 0, left: 0 };
  safe = mode === PAGE ? safeInsets(env) : { top: 20, right: 20, bottom: 20, left: 20 };
  stage?.setSafe(safe.left, safe.right, mode === PAGE ? safe.bottom : 20, mode === PAGE);
  if (compartment) {
    compartment.insets = mode === PAGE ? { left: safe.left, right: safe.right } : { left: 20, right: 20 };
    const visualH = window.visualViewport?.height ?? vh;
    const t = (parseFloat(getComputedStyle(document.documentElement).fontSize) || 16) / 16;
    compartment.setRoom(mode === PAGE ? pageSheetRoom(vh, visualH, Math.min(3, Math.max(1, t)), compartment.minimum) : floatingCompartmentRoom(vh, SLAB_MIN_H));
  }
  placeSlab();
  // Learn the new size now: the ResizeObserver reports a frame or more later (at boot, after the
  // fonts), and a layout made at the stale size would carry its label decisions over.
  stage?.resize();
  const w = dom.slab.offsetWidth;
  if (w !== slabWidth) {
    slabWidth = w;
    compartment?.relayout();
  }
  updateZones();
  stage?.invalidate();
}

/** Applied every frame of the compartment spring: slab size and top, the compartment height. */
function placeSlab() {
  const vw = document.documentElement.clientWidth;
  const vh = document.documentElement.clientHeight;
  const c = compartmentHeight.value;
  dom.slab.style.setProperty('--c', `${Math.round(c * 100) / 100}px`);
  if (mode === PAGE) return;
  const { w, h } = floatingSlab(vw, vh, c, zoomed);
  dom.slab.style.setProperty('--w', `${w}px`);
  dom.slab.style.setProperty('--h', `${h}px`);
  dom.slab.style.setProperty('--top', `${floatingTop(vh, h, c)}px`);
}

function slabAnimator(dt) {
  const target = compartment.open ? compartment.height : 0;
  if (target !== compartmentHeight.target) compartmentHeight.to(target, reduced.matches);
  const moving = compartmentHeight.step(dt);
  placeSlab();
  if (!compartment.open && compartmentHeight.value === 0) dom.compartment.classList.remove('shown');
  return moving;
}

function setZoom(on) {
  zoomed = on;
  dom.slab.classList.toggle('zoomed', on);
  sizeSlab();
}

/**
 * On-screen keyboard: the layout never resizes for it; while a field is focused the
 * slab translates (transform only) so 20 px below the field stay visible.
 */
function keyboardLift() {
  const vv = window.visualViewport;
  const field = document.activeElement?.matches?.('input') ? document.activeElement : null;
  let lift = 0;
  if (vv && field) {
    const current = parseFloat(dom.slab.style.getPropertyValue('--lift')) || 0;
    const bottom = field.getBoundingClientRect().bottom - current + KEYBOARD_CLEARANCE;
    lift = Math.max(0, Math.ceil(bottom - (vv.offsetTop + vv.height)));
  }
  const value = lift > 0 ? `${-lift}px` : '';
  if (dom.slab.style.getPropertyValue('--lift') !== value) {
    if (value) dom.slab.style.setProperty('--lift', value);
    else dom.slab.style.removeProperty('--lift');
  }
}

/**
 * Chrome zones no label may enter: the dots and the gear, plus the visible actions;
 * it shows; in Page mode they follow the safe area.
 */
function updateZones() {
  if (!stage) return;
  // The live box, not stage.w: the stage learns its new size from a ResizeObserver a frame later.
  const s = dom.stage.getBoundingClientRect();
  const w = s.width;
  // Below 160 × 64 the chrome hides; its actions stay on the keys.
  dom.slab.classList.toggle('chromeless', w < CHROME_MIN_W || s.height < CHROME_MIN_H);
  const touch = touchFirst.matches;
  let zones;
  if (mode === PAGE) {
    // The × and gear targets (44 × 44 on the chrome line, env(top) + 26) plus 8 px of clearance,
    // and the status-bar strip above the safe area, which no label may enter.
    const bottom = safeEnv.top + PAGE_LINE + PAGE_TARGET / 2 + 8;
    zones = [
      { x: 0, y: 0, w: safe.left + 6 + PAGE_TARGET / 2 + 8, h: bottom },
      { x: w - safe.right - 7 - PAGE_TARGET / 2 - 8, y: 0, w: safe.right + 7 + PAGE_TARGET / 2 + 8, h: bottom },
    ];
    if (safe.top > 20) zones.push({ x: 0, y: 0, w, h: safe.top });
  } else {
    zones = chromeZones(w, touch);
  }
  for (const button of [dom.addFiles, dom.download]) {
    if (button.hidden) continue;
    const r = button.getBoundingClientRect();
    if (r.width > 0) zones.push({ x: r.left - s.left - 8, y: 0, w: r.width + 16, h: Math.max(LABEL_ZONE, r.bottom - s.top + 8) });
  }
  stage.zones = zones;
  stage.invalidate();
}

// ---- intake -------------------------------------------------------------------------------

function wireInput() {
  dom.auth.addEventListener('submit', submitToken);
  dom.addFiles.addEventListener('click', (event) => {
    (event.shiftKey && !touchFirst.matches ? dom.folder : dom.picker).click();
  });
  dom.picker.addEventListener('change', () => {
    ingest([...dom.picker.files]);
    dom.picker.value = '';
  });
  dom.folder.addEventListener('change', () => {
    ingest([...dom.folder.files]);
    dom.folder.value = '';
  });

  addEventListener('dragenter', (e) => {
    if (!hasFiles(e)) return;
    e.preventDefault();
    dragDepth += 1;
    if (dragDepth === 1) dragOver(e);
  });
  addEventListener('dragover', (e) => {
    if (!hasFiles(e)) return;
    e.preventDefault();
    e.dataTransfer.dropEffect = 'copy';
  });
  addEventListener('dragleave', (e) => {
    if (!hasFiles(e)) return;
    dragDepth = Math.max(0, dragDepth - 1);
    if (dragDepth === 0) dragEnd();
  });
  addEventListener('drop', async (e) => {
    if (!hasFiles(e)) return;
    e.preventDefault();
    dragDepth = 0;
    dragEnd();
    ingest(await droppedFiles(e.dataTransfer));
  });
  addEventListener('paste', (e) => {
    if (!dom.auth.hidden) return;
    const payload = pastedInput(e, document.activeElement);
    if (!payload) return;
    e.preventDefault();
    if (payload.message) flash(payload.message);
    else ingest(payload.files, { clipboard: payload.clipboard });
  });

  // Pointer gestures by pointerType; a tap acts through the click that follows it, so
  // opening the picker keeps the user activation browsers require.
  dom.stage.addEventListener('pointerdown', (e) => {
    if (stage.focused) {
      stage.focused = false;
      stage.invalidate();
    }
    stage.pointerDown(e);
  });
  dom.stage.addEventListener('pointermove', (e) => stage.pointerMove(e));
  dom.stage.addEventListener('pointerup', (e) => stage.pointerUp(e));
  dom.stage.addEventListener('pointercancel', (e) => stage.pointerCancel(e));
  dom.stage.addEventListener('pointerleave', (e) => stage.pointerLeave(e));
  dom.stage.addEventListener('contextmenu', (e) => {
    if (!e.target.closest('input')) e.preventDefault();
  });
  dom.stage.addEventListener('click', (e) => {
    const label = e.target.closest('.ml.pickable');
    if (label) {
      selectGroup(Number(label.dataset.group));
      return;
    }
    if (e.target.closest('button, input, form, a')) return;
    const tap = stage.takeTap();
    if (!tap || !dom.auth.hidden) return;
    if (session.count === 0) {
      (e.shiftKey && !touchFirst.matches ? dom.folder : dom.picker).click();
      return;
    }
    const hit = stage.hitTest(tap.x, tap.y);
    if (!hit) return;
    if (hit.type === 'group') selectGroup(hit.group);
    else if (stage.selection?.type === 'file' && stage.selection.index === hit.index) clearSelection();
    else selectFile(hit.index);
  });

  dom.slab.querySelector('.dots').addEventListener('click', (e) => {
    const action = e.target.closest('button')?.dataset.action;
    if (action === 'clear') clearSession();
    if (action === 'restore') setZoom(false);
    if (action === 'zoom') setZoom(!zoomed);
  });
  dom.gear.addEventListener('click', () => toggleSettings());
  dom.filterBand.addEventListener('click', () => (filterOpen ? closeFilter() : openFilter()));
  dom.stage.addEventListener(
    'wheel',
    (e) => {
      if (!loupe?.open) return;
      e.preventDefault();
      const r = dom.stage.getBoundingClientRect();
      loupe.zoomBy(e.deltaY * (e.deltaMode === 1 ? 16 : 1), e.clientX - r.left, e.clientY - r.top);
    },
    { passive: false },
  );
  addEventListener('keyup', (e) => {
    if (e.key === ' ' && (loupe?.open || loupeWant)) closeLoupe();
  });
  addEventListener('blur', closeLoupe);
  dom.download.addEventListener('click', () => downloadAll());
  dom.files.addEventListener('keydown', listKeys);
  dom.files.addEventListener('focus', () => {
    stage.focused = dom.files.matches(':focus-visible');
    stage.invalidate();
  });
  dom.files.addEventListener('blur', () => {
    stage.focused = false;
    stage.invalidate();
  });
  addEventListener('keydown', globalKeys);
  addEventListener('beforeunload', (e) => {
    if (compartment.pending || session.batches.some((b) => b.phase === 'uploading')) e.preventDefault();
  });
  reduced.addEventListener('change', () => stage.invalidate());
}

function hasFiles(e) {
  return [...(e.dataTransfer?.types || [])].includes('Files');
}

/**
 * DRAG_OVER: `Release` + `{count} files`. Over IDLE the field gathers; over a session the
 * files dim to 0.35 and the same title block shows centred over them with the text halo.
 */
function dragOver(e) {
  const n = [...(e.dataTransfer.items || [])].filter((i) => i.kind === 'file').length;
  clearTimeout(titleReset);
  dom.slab.classList.add('drag');
  dom.title.textContent = 'Release';
  delete dom.hint.dataset.home;
  dom.hint.textContent = n > 0 ? formatFiles(n) : 'Files';
  stage.layoutTitle();
  stage.dragEnter();
}

function dragEnd() {
  dom.slab.classList.remove('drag');
  stage.dragLeave();
  clearTimeout(titleReset);
  // Over a session the block fades out first (120 ms), so `Lighter` never shows over the files.
  if (session.count > 0) titleReset = setTimeout(restoreTitle, 140);
  else restoreTitle();
}

function restoreTitle() {
  dom.title.textContent = 'Lighter';
  setIdleHint();
}

function setIdleHint() {
  dom.hint.dataset.home = hoverNone.matches ? 'Drop files, paste or tap to browse' : 'Drop files, paste or click to browse';
  dom.hint.textContent = dom.hint.dataset.home;
  stage?.layoutTitle();
}

/** Files from a drop, walking folders (webkitGetAsEntry) after the drop. */
async function droppedFiles(dt) {
  const entries = [...(dt.items || [])].filter((i) => i.kind === 'file').map((i) => i.webkitGetAsEntry?.());
  if (entries.length === 0 || entries.some((e) => !e)) return [...dt.files];
  const out = [];
  const walk = async (entry, prefix) => {
    if (entry.isFile) {
      const file = await new Promise((res, rej) => entry.file(res, rej)).catch(() => null);
      if (file) out.push(prefix ? new File([file], file.name, { type: file.type, lastModified: file.lastModified }) : file);
      return;
    }
    if (!entry.isDirectory) return;
    const reader = entry.createReader();
    for (;;) {
      const batch = await new Promise((res, rej) => reader.readEntries(res, rej)).catch(() => []);
      if (batch.length === 0) break;
      for (const child of batch) await walk(child, `${prefix}${entry.name}/`);
    }
  };
  for (const e of entries) await walk(e, '');
  return out;
}

function inputEntry(file) {
  return { name: file.name, size: file.size, file, group: schema.groupIndexForName(file.name), hash: nameHash(file.name) };
}

function ingest(files, { clipboard = false } = {}) {
  if (files.length === 0) return;
  const accepted = [];
  let skipped = 0;
  for (const f of files) {
    if (IGNORED.has(f.name.toLowerCase()) || (schema.knowsExtensions && !schema.codecForName(f.name))) {
      skipped += 1;
      continue;
    }
    accepted.push(f);
  }
  if (skipped > 0) flash(`Skipped ${formatFiles(skipped)} ${DOT} unsupported`);
  if (accepted.length === 0) return;
  // Files dropped on an empty slab start a new session: a cleared one is gone for good.
  if (session.count === 0) history.clear();
  const first = session.count === 0;
  const entries = accepted.map(inputEntry);
  dom.slab.classList.add('has-files');
  stage.dropped(first);
  if (accepted.length === 1) {
    const batch = session.addBatch('single', 1, entries);
    batch.clipboard = clipboard;
    runSingle(batch);
  } else runSession(session.addBatch('session', entries.length, entries));
  if (compartment.pending) settingsChanged();
  uiTick();
}

// ---- single file: POST /api/v1/compress ---------------------------------------------------

/** Older servers only return a new file when it shrinks. Explicit transforms can grow it. */
function resultCell(base, { result, original, compressed }) {
  const done = result ? result === 'done' : compressed < original;
  return pack({ ...base, state: done ? DONE : FINAL, value: done ? savingsPercent(original, compressed) : 0 });
}

async function runSingle(batch, rerun = false) {
  // The file may leave the page (Delete) while it uploads: address it by batch, not index.
  const owner = session;
  const at = () => owner.indexOf(batch, 0);
  const file = at() >= 0 ? session.files[at()] : batch.parked.get(0)?.file;
  if (!file) return;
  const cell = session.cellOf(batch, 0);
  const previousPhase = batch.phase;
  const settings = uploadSettings();
  const config = settings.sessionConfig(schema);
  const fileConfig = at() >= 0 ? fileOverrides(at(), settings) : null;
  const group = cell & 0xff;
  const hash = (cell >>> 19) & 0xff;
  batch.abort.abort();
  batch.abort = new AbortController();
  batch.phase = 'uploading';
  batch.sent = 0;
  batch.total = file.size;
  session.cellFor(batch, 0, pack({ group, hash, state: ACTIVE, value: 0 }));
  schedulePreviews(); // decode the local copy while it uploads, so the halftone has the image
  try {
    const result = await authed(() =>
      api.compress(file, config, fileConfig, {
        signal: batch.abort.signal,
        onProgress: (sent, total, done) => {
          batch.sent = done ? batch.total : sent;
          batch.total = total || batch.total;
          if (done) batch.phase = 'running';
          scheduleUi();
        },
      }),
    );
    if (owner !== session) return;
    batch.result = result;
    batch.inputs?.delete(0);
    session.messageFor(batch, 0, '');
    session.resultFor(batch, 0, result.compressed, result.name, result.ssim ?? null);
    if (at() >= 0 && !stage.hasPreview(at())) await revealPreview(at(), result.blob);
    if (owner !== session) return;
    batch.phase = 'finished';
    session.cellFor(batch, 0, resultCell({ group, hash }, result));
    if (batch.clipboard && !rerun) await clipboardResult(result);
    else if (!rerun) announce(`${result.name} ${DOT} ${formatBytes(result.original)} ${ARROW} ${formatBytes(result.compressed)}, ${formatChange(result.original, result.compressed)}`);
  } catch (err) {
    if (err.name === 'AbortError' || owner !== session) return;
    if (rerun && batch.result) {
      // A failed retry must leave the previous local download and its totals intact.
      batch.phase = previousPhase;
      session.cellFor(batch, 0, cell);
      throw err;
    }
    batch.phase = 'failed';
    const message = err.message || 'Failed';
    session.messageFor(batch, 0, message);
    session.cellFor(batch, 0, pack({ group, hash, state: FINAL, value: ERROR_VALUE }));
    announce(`${file.name} ${DOT} ${message}`);
    if (rerun) throw err;
  } finally {
    uiTick();
  }
}

/**
 * Before a single file turns finished, wait (≤ 600 ms) for its preview so the develop front
 * resolves into the image; the output is decoded when the input could not be (HEIC → JPEG).
 */
async function revealPreview(i, output) {
  if (session.count > TILE_LIMIT || !LOCAL_PREVIEW_GROUPS.has(groupOf(session.cells[i]))) return;
  const owner = session;
  const job = (async () => {
    await previewJobs.get(i);
    if (session === owner && !stage.hasPreview(i) && output) await startLocalPreview(i, [output]);
  })();
  await Promise.race([job, new Promise((r) => setTimeout(r, PREVIEW_TIMEOUT_MS))]);
}

/**
 * Clipboard round trip: a pasted image goes back on the clipboard compressed, with a
 * one-frame rim pulse and `Copied · 2.1 MB  −88%`. Browsers write PNG images only; any other
 * result stays a download.
 */
async function clipboardResult(result) {
  const change = formatChange(result.original, result.compressed);
  const blob = result.blob;
  const supported = typeof ClipboardItem === 'function' && (typeof ClipboardItem.supports !== 'function' || ClipboardItem.supports(blob.type));
  if (navigator.clipboard?.write && supported && blob.type === 'image/png') {
    try {
      await navigator.clipboard.write([new ClipboardItem({ [blob.type]: blob })]);
      rimPulse();
      flash(`Copied ${DOT} ${formatBytes(result.compressed)}  ${change}`);
      return;
    } catch (err) {
      console.warn('clipboard write failed', err);
    }
  }
  announce(`${result.name} ${DOT} ${formatBytes(result.original)} ${ARROW} ${formatBytes(result.compressed)}, ${change}`);
}

/** The slab's rim lit for one frame. */
function rimPulse() {
  dom.slab.classList.add('pulse');
  requestAnimationFrame(() => requestAnimationFrame(() => dom.slab.classList.remove('pulse')));
}

/** The monitor this slab's previews are sized for (fixed for the session). */
function previewScreen() {
  stage.previewEdge();
  return session.previewSizing?.screen ?? screenPixels();
}

function uploadSettings() {
  return compartment.applying ? overrides : applied;
}

function fileOverrides(index, settings = uploadSettings()) {
  const g = schema.groupByIndex(session.cells[index] & 0xff);
  const codec = schema.codecForName(session.names[index] || '');
  return settings.fileConfig(schema, index, g?.id, codec?.id);
}

// ---- many files: POST /api/v1/sessions + WebSocket -------------------------------------------

async function runSession(batch) {
  const config = uploadSettings().sessionConfig(schema);
  const files = session.files.slice(batch.offset, batch.offset + batch.count);
  const perFile = {};
  for (let i = 0; i < batch.count; i += 1) {
    const o = fileOverrides(batch.offset + i);
    if (o) perFile[i] = o;
  }
  batch.total = files.reduce((a, f) => a + f.size, 0);
  try {
    const { id } = await authed(() =>
      api.createSession(files, config, perFile, previewScreen(), {
        signal: batch.abort.signal,
        onProgress: (sent, total) => {
          batch.sent = sent;
          batch.total = total || batch.total;
          scheduleUi();
        },
      }),
    );
    batch.id = id;
    batch.phase = 'running';
    batch.sent = batch.total;
    rememberSessions();
    if (batch.parked.size > 0) syncRemoved(batch);
    connect(batch);
  } catch (err) {
    if (err.name === 'AbortError') return;
    failBatch(batch, err.message || 'Upload failed');
  }
  uiTick();
}

function failBatch(batch, message) {
  batch.phase = 'failed';
  batch.error = message;
  for (let i = batch.offset; i < batch.offset + batch.count; i += 1) {
    const v = session.cells[i];
    if (stateOf(v) >= DONE) continue;
    session.messages[i] = message;
    session.setCell(i, pack({ group: groupOf(v), hash: (v >>> 19) & 0xff, state: FINAL, value: ERROR_VALUE }));
  }
  for (const entry of batch.parked.values()) {
    if (stateOf(entry.cell) >= DONE) continue;
    entry.message = message;
    entry.cell = pack({ group: groupOf(entry.cell), hash: (entry.cell >>> 19) & 0xff, state: FINAL, value: ERROR_VALUE });
  }
  flash(message);
  announce(`${formatFiles(batch.count)} ${DOT} ${message}`);
}

function connect(batch, attempt = 0) {
  let ws;
  try {
    ws = api.socket(batch.id);
  } catch (err) {
    failBatch(batch, err.message);
    return;
  }
  batch.socket = ws;
  let opened = false;
  let snapshot = true; // the first binary message after a connect restates every cell
  ws.onopen = () => {
    opened = true;
    attempt = 0;
  };
  ws.onmessage = (e) => {
    if (batch.socket !== ws || batch.phase !== 'running') return;
    if (typeof e.data !== 'string') {
      try {
        session.applyFrame(batch, e.data, snapshot);
        snapshot = false;
      } catch (err) {
        console.warn('bad cell frame', err);
      }
      stage.invalidate();
      return;
    }
    let msg;
    try {
      msg = JSON.parse(e.data);
    } catch {
      return;
    }
    if (msg.type === 'totals') {
      if (!batch.sized) session.setRemoteTotals(batch, msg);
    } else if (msg.type === 'results' && Array.isArray(msg.items)) {
      for (const [index, out, name, score] of msg.items) session.resultFor(batch, index, out, name, score);
    } else if (msg.type === 'end') {
      finishBatch(batch);
    } else if (msg.type === undefined || msg.type === 'header') {
      learnGroups(msg.groups);
    }
    stage.invalidate();
  };
  ws.onclose = (e) => {
    if (batch.socket !== ws) return;
    batch.socket = null;
    if (batch.phase !== 'running') return;
    if (e.code === 4401 || e.code === 1008) {
      authed(() => api.summary(batch.id)).then(() => connect(batch, attempt + 1), () => {});
      return;
    }
    // The server may close right after the last frame; the summary says whether it is done.
    // Connection trouble is a transient message in the slot, never a status bar.
    const retry = () => {
      if (attempt === 0) flash(`Reconnecting${ELLIPSIS}`);
      setTimeout(() => connect(batch, attempt + 1), Math.min(8000, 500 * 2 ** attempt));
    };
    authed(() => api.summary(batch.id))
      .then((s) => {
        if (s.settled ?? (s.count !== undefined && s.done !== undefined && s.done >= s.count)) finishBatch(batch, s);
        else if (attempt < 6) retry();
        else failBatch(batch, 'Connection lost');
      })
      .catch((err) => {
        if (err instanceof HttpError && err.status === 404) failBatch(batch, 'Session expired');
        else if (attempt < 6) retry();
        else failBatch(batch, opened ? 'Connection lost' : 'Server unreachable');
      });
  };
}

function learnGroups(groups) {
  if (!Array.isArray(groups)) return;
  let added = false;
  for (const g of groups) {
    const index = g.index ?? g.id;
    if (typeof index !== 'number' || schema.groupByIndex(index)) continue;
    schema.groups.push({ id: g.key || `group${index}`, index, name: g.name || `Group ${index}`, tint: g.tint || [0.14, 0.14, 0.15], params: [] });
    added = true;
  }
  if (added) {
    schema.groups.sort((a, b) => a.index - b.index);
    stage.setSchema(schema);
  }
}

async function finishBatch(batch, summary) {
  if (batch.phase !== 'running') return;
  const owner = session;
  batch.phase = 'finishing';
  batch.socket?.close(1000);
  try {
    const s = summary || (await authed(() => api.summary(batch.id)));
    if (owner !== session || batch.phase !== 'finishing') return;
    applySummary(batch, s);
  } catch (err) {
    console.warn('summary failed', err);
  }
  if (owner !== session || batch.phase !== 'finishing') return;
  batch.phase = 'finished';
  namePages.clear();
  if (compartment.pending) settingsChanged();
  const t = session.totals();
  const failed = session.errorCount;
  announce(`${formatFiles(session.count)} done ${DOT} ${formatBytes(t.inTotal)} ${ARROW} ${formatBytes(t.after)}, ${formatChange(t.inTotal, t.after)}${failed ? `, ${formatCount(failed)} failed` : ''}`);
  uiTick();
}

function applySummary(batch, s) {
  if (!s) return;
  batch.archive = s.archive || null;
  if (Array.isArray(s.files)) {
    for (const f of s.files) {
      const i = session.indexOf(batch, f.index);
      if (i >= 0) {
        if (session.names[i] === undefined && f.name) session.names[i] = f.name;
        if (f.in >= 0) session.setSize(i, f.in);
      }
      if (Number.isFinite(f.out)) session.resultFor(batch, f.index, f.out, f.output, f.ssim ?? null);
      if (f.error) session.messageFor(batch, f.index, f.error);
    }
  }
  if (!batch.sized && s.in !== undefined) {
    session.setRemoteTotals(batch, { in: s.in, in_done: s.in_done ?? s.in, out_done: s.out ?? s.out_done ?? 0, groups: s.groups });
  }
}

function rememberSessions() {
  const ids = session.batches.filter((b) => b.kind === 'session' && b.id).map((b) => b.id);
  try {
    sessionStorage.setItem(SESSIONS_KEY, JSON.stringify(ids));
  } catch {
    /* storage disabled: no reattach after reload */
  }
}

/** After a reload, pick running and finished sessions of this tab back up. */
async function reattach() {
  let ids = [];
  try {
    ids = JSON.parse(sessionStorage.getItem(SESSIONS_KEY) || '[]');
  } catch {
    ids = [];
  }
  for (const id of ids) {
    let s;
    try {
      s = await authed(() => api.summary(id));
    } catch {
      continue;
    }
    const count = s.count || 0;
    if (count === 0) continue;
    const entries = Array.isArray(s.files) && s.files.length === count ? s.files.map((f) => ({ name: f.name, size: f.in, file: null, group: f.group ?? schema.groupIndexForName(f.name || ''), hash: nameHash(f.name || '') })) : null;
    const first = session.count === 0;
    const batch = session.addBatch('session', count, entries);
    batch.id = id;
    batch.phase = 'running';
    dom.slab.classList.add('has-files');
    stage.dropped(first);
    // Files this tab had removed stay off the page (the server kept them for undo).
    if (Array.isArray(s.removed) && s.removed.length > 0) {
      const gone = session.remove(s.removed.map((j) => session.indexOf(batch, j)));
      if (gone) remapPage(gone.remap);
    }
    applySummary(batch, s);
    learnGroups(s.groups);
    connect(batch);
  }
  rememberSessions();
  uiTick();
}

async function lookupNamesPage(batch, from) {
  const owner = session;
  const generation = batch.generation;
  const page = await authed(() => api.files(batch.id, from, 64));
  if (owner !== session || generation !== batch.generation) return;
  for (const f of page.files || []) {
    const i = session.indexOf(batch, f.index);
    if (i < 0) continue;
    if (f.name) session.names[i] = f.name;
    if (f.in >= 0) session.setSize(i, f.in);
    if (Number.isFinite(f.out) && !batch.local?.has(f.index)) session.resultFor(batch, f.index, f.out, f.output, f.ssim ?? null);
  }
}

const namePages = new Map();
function lookupNames(index) {
  const loc = session.locate(index);
  const batch = loc?.batch;
  if (!batch?.id) return Promise.reject(new Error('unknown'));
  const from = Math.floor(loc.server / 64) * 64;
  const key = `${batch.id}:${from}`;
  if (!namePages.has(key)) {
    namePages.set(key, lookupNamesPage(batch, from).catch(() => namePages.delete(key)));
  }
  return namePages.get(key);
}

// ---- previews -----------------------------------------------------------------------------

// Server first: the codec's own decode reads every format. When the server has none (yet), the
// page decodes its local copy of the file right away, so the develop effect always works from the
// real image. One decode at a time, scaled while decoding, at the slab's edge.

let previewQueue = Promise.resolve();
const previewJobs = new Map(); // index → local decode in flight

/** Run `fn` after earlier preview work, unless the session was swapped in the meantime. */
function queuePreview(fn) {
  const owner = session;
  const job = previewQueue.then(() => (session === owner ? fn() : false)).catch(() => false);
  previewQueue = job;
  return job;
}

function schedulePreviews() {
  if (session.count > TILE_LIMIT) return;
  for (let i = 0; i < session.count; i += 1) {
    const known = previewState.get(i);
    if (known === 'pending' || known === 'done') continue;
    const v = session.cells[i];
    const batch = session.batchOf(i);
    const local = !!session.files[i] && LOCAL_PREVIEW_GROUPS.has(groupOf(v));
    if (batch?.kind === 'session' && batch.id && stateOf(v) >= ACTIVE && (known === undefined || (known === 'retry' && stateOf(v) >= DONE))) {
      previewState.set(i, 'pending');
      queuePreview(() => serverPreview(batch, i));
    } else if (local && (batch?.kind === 'single' ? known === undefined : known === 'none')) {
      startLocalPreview(i, [session.files[i]]);
    }
  }
}

async function serverPreview(batch, index) {
  const owner = session;
  const server = batch.serverIndex(index - batch.offset);
  let preview = null;
  try {
    const edge = stage.previewEdge();
    const p = await authed(() => api.preview(batch.id, server, edge));
    if (p?.type === 'rgba') preview = { type: 'luma', ...lumaFromRgba(p.pixels, p.width, p.height) };
    else if (p?.type === 'image') preview = { type: 'luma', ...(await decodeImage(p.blob, edge)) };
    else if (p?.type === 'peaks') preview = { type: 'peaks', peaks: p.peaks };
    else if (p?.type === 'page') preview = { type: 'page', aspect: p.aspect };
  } catch {
    preview = null;
  }
  if (session !== owner) return;
  // Files may have left or returned meanwhile (Delete, undo): find this one again.
  const i = session.indexOf(batch, server);
  if (i < 0) {
    const parked = batch.parked.get(server);
    if (parked && preview) parked.extra = { ...parked.extra, preview, state: 'done' };
    return;
  }
  if (preview) {
    stage.setPreview(i, preview);
    previewState.set(i, 'done');
    return;
  }
  const v = session.cells[i];
  if (session.files[i] && LOCAL_PREVIEW_GROUPS.has(groupOf(v))) previewState.set(i, 'none');
  else previewState.set(i, stateOf(v) >= DONE ? 'done' : 'retry');
  schedulePreviews();
}

function startLocalPreview(i, blobs) {
  previewState.set(i, 'pending');
  const job = queuePreview(() => localPreview(i, blobs));
  previewJobs.set(i, job);
  return job;
}

/** Decode the first of `blobs` the browser can read: an image, one video frame, or audio peaks. */
async function localPreview(index, blobs) {
  const group = groupOf(session.cells[index]);
  const loc = session.locate(index);
  const edge = stage.previewEdge();
  let preview = null;
  for (const blob of blobs) {
    if (!blob || preview) continue;
    if (group === 0) {
      const p = await decodeImage(blob, edge).catch(() => null);
      if (p) preview = { type: 'luma', ...p };
    } else if (group === 2) {
      const p = await decodeVideo(blob, edge);
      if (p) preview = { type: 'luma', ...p };
    } else if (group === 3) {
      const peaks = await decodeAudio(blob);
      if (peaks) preview = { type: 'peaks', peaks };
    }
  }
  const i = loc ? session.indexOf(loc.batch, loc.server) : -1;
  previewJobs.delete(i);
  if (i < 0) {
    const parked = loc?.batch.parked.get(loc.server);
    if (parked && preview) parked.extra = { ...parked.extra, preview, state: 'done' };
    return false;
  }
  if (preview) {
    stage.setPreview(i, preview);
    previewState.set(i, 'done');
    return true;
  }
  // The server may still produce one once the engine has decoded the file.
  const batch = loc.batch;
  previewState.set(i, batch.kind === 'session' && batch.id && stateOf(session.cells[i]) < DONE ? 'retry' : 'done');
  return false;
}

// ---- settings -----------------------------------------------------------------------------

function selectFile(index) {
  stage.select({ type: 'file', index });
  syncOptions();
  dom.files.setAttribute('aria-activedescendant', optionId(index));
  openCompartment({ type: 'file', index });
  loadResultName(index);
}

function selectGroup(groupIndex) {
  const g = schema.groupByIndex(groupIndex);
  if (!g) return;
  stage.select({ type: 'group', group: groupIndex });
  if (document.getElementById(`group-${groupIndex}`)) dom.files.setAttribute('aria-activedescendant', `group-${groupIndex}`);
  openCompartment({ type: 'group', group: g.id, index: groupIndex });
}

function clearSelection() {
  stage.select(null);
  closeCompartment();
}

function toggleSettings(tab = 'all') {
  if (compartment.open && compartment.scope.type === 'tabs') closeScope();
  else {
    stage.select(null);
    openCompartment({ type: 'tabs', tab });
  }
}

// ---- filter row -----------------------------------------------------------------------

/** Ctrl/⌘+K, Ctrl/⌘+F or the band above the bottom edge: the filter row with its session row. */
function openFilter() {
  if (session.count === 0) return;
  filterOpen = true;
  stage.select(null);
  openCompartment({ type: 'filter', codec: filterCodec });
  compartment.focusFilter();
}

function closeFilter() {
  filterOpen = false;
  filterCodec = null;
  stage.setHighlight(null);
  if (compartment.open && compartment.scope.type === 'filter') closeCompartment();
}

/**
 * The filter changed: a type match lights its files (their band in the mosaic), and the current
 * filename match is selected so ↑/↓ show where it is.
 */
function filterChanged({ types, matches, current }) {
  if (compartment.scope?.type === 'filter') filterCodec = compartment.scope.codec || null;
  let highlight = null;
  if (types.length > 0) {
    const codecs = new Set(types);
    const groups = new Set();
    for (const id of codecs) {
      const g = schema.group(schema.codec(id)?.group);
      if (g) groups.add(g.index);
    }
    const files = new Set();
    if (session.count <= TILE_LIMIT) {
      for (let i = 0; i < session.count; i += 1) {
        const c = schema.codecForName(session.names[i] || '');
        if (c && codecs.has(c.id)) files.add(i);
      }
    }
    highlight = { groups, files };
  }
  stage.setHighlight(highlight);
  if (current >= 0) {
    stage.select({ type: 'file', index: current });
    dom.files.setAttribute('aria-activedescendant', optionId(current));
    const nth = matches.findIndex((m) => m.index === current) + 1;
    announce(`${session.names[current] || `File ${formatCount(current + 1)}`}, ${formatCount(nth)} of ${formatCount(matches.length)}`);
  } else if (stage.selection?.type === 'file') {
    stage.select(null);
  }
}

/** Escape closes the settings, clears the selection, then clears the filter. */
function closeScope() {
  if (filterOpen && compartment.open && compartment.scope.type !== 'filter') {
    openCompartment({ type: 'filter', codec: filterCodec });
    return;
  }
  if (compartment.scope?.type === 'filter') {
    closeFilter();
    return;
  }
  closeCompartment(false);
}

function openCompartment(scope) {
  dom.compartment.classList.add('shown');
  compartment.show(scope);
  dom.filterBand.setAttribute('aria-expanded', String(scope.type === 'filter'));
  dom.gear.setAttribute('aria-expanded', String(scope.type === 'tabs'));
  dom.slab.classList.toggle('settings', scope.type === 'tabs');
  stage.setRecede(scope.type === 'tabs');
  stage.invalidate();
}

/** Close the compartment; `deselect` false keeps the selection (Escape's first step). */
function closeCompartment(deselect = true) {
  // Focus inside the closing compartment returns to the file list, not to the page body.
  if (dom.compartment.contains(document.activeElement)) dom.files.focus({ preventScroll: true });
  compartment.hide();
  dom.compartment.classList.add('shown');
  dom.gear.setAttribute('aria-expanded', 'false');
  dom.filterBand.setAttribute('aria-expanded', 'false');
  dom.slab.classList.remove('settings');
  stage.setRecede(false);
  if (deselect) stage.select(null);
  stage.invalidate();
}

function refreshPips() {
  stage.pips = new Set([...overrides.files.keys()].filter((i) => overrides.hasAny({ type: 'file', index: i })));
  stage.invalidate();
}

/** A change with no matching files sets the defaults for future drops. */
function settingsChanged() {
  const { count, affects } = overrides.changesSince(applied, schema, session);
  compartment.pendingAffects = affects;
  if (!count && !compartment.applying) applied = overrides.clone();
  compartment.pending = count;
  dom.gear.classList.toggle('pending', count > 0);
  dom.gear.setAttribute('aria-label', count ? 'Settings, unapplied changes' : 'Settings');
  refreshPips();
}

function discardSettings() {
  if (compartment.applying) return;
  compartment.overrides = overrides = applied.clone();
  settingsChanged();
  compartment.render();
}

async function applySettings() {
  if (compartment.applying || session.live) return;
  const changes = overrides.changesSince(applied, schema, session);
  if (!changes.count) return;
  const owner = session;
  compartment.applying = true;
  compartment.render();
  try {
    // Each drop owns its server indices. Submit each batch once, even with overlapping edits.
    const tasks = owner.batches.map((batch) => rerun(batch, changes));
    const results = await Promise.allSettled(tasks);
    if (session !== owner) return;
    const failure = results.find((r) => r.status === 'rejected');
    if (failure) flash(failure.reason.message || 'Apply failed');
    else {
      applied = overrides.clone();
      announce(`Applied settings to ${formatFiles(changes.count)}`);
    }
  } finally {
    if (session === owner) {
      compartment.applying = false;
      settingsChanged();
      compartment.render();
      uiTick();
    }
  }
}

async function rerun(batch, changes) {
  if (!batch.count) return;
  if (batch.kind === 'single') {
    if (changes.affects(batch.offset)) await runSingle(batch, true);
    return;
  }
  // /apply changes the session config as a whole. List only edited file tiers so the server
  // preserves unrelated file overrides, including ones set before the page was reloaded.
  const body = { files: [], overrides: {} };
  if (changes.sessionChanged) body.config = overrides.sessionConfig(schema);
  let affected = false;
  for (let i = batch.offset; i < batch.offset + batch.count; i += 1) {
    if (!changes.affects(i)) continue;
    affected = true;
    if (!changes.files.has(i)) continue;
    const server = batch.serverIndex(i - batch.offset);
    body.files.push(server);
    const o = fileOverrides(i);
    if (o) body.overrides[server] = o;
  }
  if (!affected) return;
  const owner = session;
  if (batch.id) {
    try {
      await authed(() => api.apply(batch.id, body));
      if (owner !== session) return;
      batch.generation = (batch.generation || 0) + 1;
      namePages.clear();
      // Only previously imported outputs need invalidating, even for a large batch.
      for (const server of batch.inputs?.keys() || []) {
        const index = session.indexOf(batch, server);
        if (index >= 0 && changes.affects(index)) batch.inputs.delete(server);
      }
      // Big sessions send cells and totals only. Discard cached output names for pages the
      // user has inspected so a format change can't leave an old extension on the download.
      if (batch.serverCount > 100) {
        for (let i = batch.offset; i < batch.offset + batch.count; i += 1) {
          if (!session.outputNames[i] || !changes.affects(i)) continue;
          session.outputNames[i] = undefined;
          session.scores[i] = undefined;
          session.setResult(i, NaN);
        }
      }
      batch.phase = 'running';
      connect(batch);
      return;
    } catch (err) {
      // Earlier servers lack /apply. Only this tab's original uploads can be retried locally.
      if (!(err instanceof HttpError && [404, 405, 501].includes(err.status))) throw err;
    }
  }
  if (owner !== session) return;
  const indices = [];
  for (let i = batch.offset; i < batch.offset + batch.count; i += 1) {
    if (!changes.affects(i)) continue;
    if (!session.files[i]) throw new Error('This server cannot rerun the saved session');
    indices.push(batch.serverIndex(i - batch.offset));
  }
  // Keep uploads bounded, and follow each file across removals while the request is in flight.
  for (const server of indices) {
    if (owner !== session) return;
    const i = session.indexOf(batch, server);
    if (i >= 0) await rerunLocal(i);
  }
}

async function rerunLocal(i) {
  const owner = session;
  const file = session.files[i];
  const { batch, server } = session.locate(i);
  const runs = (batch.runs ||= new Map());
  const ctrl = new AbortController();
  runs.set(server, ctrl);
  const v = session.cells[i];
  const base = { group: groupOf(v), hash: (v >>> 19) & 0xff };
  const config = overrides.sessionConfig(schema);
  const fileConfig = fileOverrides(i);
  session.setCell(i, pack({ ...base, state: ACTIVE, value: 0 }));
  try {
    const r = await authed(() => api.compress(file, config, fileConfig, { signal: ctrl.signal }));
    if (session !== owner) return;
    session.messageFor(batch, server, '');
    session.resultFor(batch, server, r.compressed, r.name, r.ssim ?? null);
    session.cellFor(batch, server, resultCell(base, r));
    (batch.local ||= new Map()).set(server, r);
    batch.inputs?.delete(server);
    batch.archive = null; // a server archive would still contain the superseded output
  } catch (err) {
    owner.cellFor(batch, server, v);
    if (err.name !== 'AbortError') throw err;
  } finally {
    runs.delete(server);
  }
}

// ---- downloads ----------------------------------------------------------------------------

/** Large batches stream cells without output names. Fetch just the selected file's page. */
function loadResultName(i) {
  if (session.canDownload(i) && !session.outputNames[i]) lookupNames(i).catch(() => {});
}

/**
 * A local result as a File the share sheet can take, or null where the page should download
 * instead: only touch-first devices save through the sheet (desktop browsers that can share
 * files still download, as their users expect).
 */
function shareable(local) {
  if (!touchFirst.matches || !local?.blob || typeof navigator.canShare !== 'function') return null;
  const file = new File([local.blob], local.name || 'download', { type: local.blob.type || 'application/octet-stream' });
  try {
    return navigator.canShare({ files: [file] }) ? file : null;
  } catch {
    return null;
  }
}

/** Phones and tablets save through the share sheet; everything else downloads. */
async function exportLocal(local) {
  const file = shareable(local);
  if (file) {
    try {
      await navigator.share({ files: [file] });
      return;
    } catch (err) {
      if (err.name === 'AbortError') return; // the user closed the sheet
      if (err.name !== 'NotAllowedError') throw err;
    }
  }
  const href = URL.createObjectURL(local.blob);
  clickDownload(href, local.name);
  setTimeout(() => URL.revokeObjectURL(href), 60_000);
}

/** Keep the saved result available. Its editable copy stays local until Apply. */
async function useResult(index) {
  if (!session.canDownload(index) || compartment.applying) return;
  const owner = session;
  const { batch, server } = owner.locate(index);
  const name = owner.outputNames[index];
  const inputs = batch.inputs ||= new Map();
  const previous = inputs.get(server);
  if (previous?.count) return selectFile(previous.offset);
  if (!name || previous === null) return;
  inputs.set(server, null); // A second click can arrive during the download.
  try {
    const local = batch.kind === 'single' ? batch.result : batch.local?.get(server);
    const blob = local?.blob || await authed(() => api.fileBlob(batch.id, server));
    if (owner !== session || owner.indexOf(batch, server) < 0 || inputs.get(server) !== null) return;
    const file = new File([blob], name, { type: blob.type });
    const entry = inputEntry(file);
    const input = owner.addBatch('single', 1, [entry]);
    inputs.set(server, input);
    input.phase = 'ready';
    input.result = { blob: file, name, original: file.size, compressed: file.size };
    owner.resultFor(input, 0, file.size, name);
    owner.cellFor(input, 0, pack({ group: entry.group, hash: entry.hash, state: FINAL, value: 0 }));
    stage.dropped(false);
    if (compartment.pending) settingsChanged();
    selectFile(input.offset);
    uiTick();
  } catch (err) {
    if (session === owner) flash(err.message || 'Could not open the result');
  } finally {
    if (inputs.get(server) === null) inputs.delete(server);
  }
}

async function downloadFile(i) {
  const loc = session.locate(i);
  if (!loc || !session.canDownload(i)) return;
  const { batch, server } = loc;
  const local = batch.kind === 'single' ? batch.result : batch.local?.get(server);
  try {
    if (local) {
      await exportLocal(local);
    } else if (batch.id) {
      const name = session.outputNames[i] || '';
      await authed(() => api.download(api.fileUrl(batch.id, server), name));
    }
  } catch (err) {
    flash(err.message || 'Download failed');
  }
}

function canDownloadAll() {
  if (session.count === 0 || session.live) return false;
  return session.batches.every((b) => b.count === 0 || b.kind === 'single' || b.archive);
}

async function downloadAll() {
  if (session.count === 1) return downloadFile(0);
  for (const b of session.batches) {
    if (b.count === 0) continue;
    try {
      if (b.kind === 'single') await downloadFile(b.offset);
      else if (b.archive) await authed(() => api.download(typeof b.archive === 'string' && b.archive.startsWith('/') ? b.archive : `/api/v1/sessions/${encodeURIComponent(b.id)}/archive`, ''));
    } catch (err) {
      flash(err.message || 'Download failed');
    }
  }
}

// ---- clear, Delete, undo / redo -------------------------------------------------

/** × clears the session (running sessions are cancelled); undo restores the view. */
function clearSession() {
  if (session.count === 0) return;
  const step = { label: 'clear', snapshot: clearNow() };
  step.undo = () => restoreSnapshot(step.snapshot);
  step.redo = () => {
    step.snapshot = clearNow();
  };
  history.push(step);
  flash(`Cleared ${DOT} ${UNDO_KEY} restores`);
}

function clearNow() {
  closeLoupe();
  for (const b of session.batches) {
    if (!b.live) continue;
    b.abort.abort();
    b.socket?.close(1000);
    if (b.id) api.cancel(b.id);
    failBatch(b, 'Cancelled');
  }
  for (const b of session.batches) for (const ctrl of b.runs?.values() || []) ctrl.abort();
  const snapshot = { session, overrides, applied, previews: new Map(stage.previews), states: new Map(previewState) };
  filterOpen = false;
  filterCodec = null;
  stage.setHighlight(null);
  closeCompartment();
  const kept = applied.clone();
  kept.files.clear();
  swapSession(new Session(), kept);
  return snapshot;
}

function restoreSnapshot(u) {
  if (session.count > 0) return;
  swapSession(u.session, u.overrides, u.applied);
  for (const [i, p] of u.previews) stage.setPreview(i, p);
  for (const [i, s] of u.states) if (s === 'done') previewState.set(i, s);
  stage.dropped(true);
  dom.slab.classList.add('has-files');
  uiTick();
}

/**
 * Delete removes the selected files from this session and leaves them on disk.
 * The server excludes them from the archive and totals until the user chooses Undo.
 */
function deleteSelected() {
  const sel = stage.selection;
  let indices = [];
  if (sel?.type === 'file') indices = [sel.index];
  else if (sel?.type === 'group') {
    for (let i = 0; i < session.count; i += 1) if (groupOf(session.cells[i]) === sel.group) indices.push(i);
  } else if (compartment.open && compartment.scope.type === 'tabs' && compartment.scope.tab === 'all') {
    clearSession(); // Ctrl/⌘+A, Delete: the whole session, as ×
    return;
  }
  if (indices.length === 0) return;
  if (indices.length === session.count) {
    clearSession();
    return;
  }
  const removed = removeFiles(indices);
  if (!removed) return;
  const step = { label: 'remove', entries: removed.entries };
  step.undo = () => restoreFiles(step.entries);
  step.redo = () => {
    step.entries = removeFiles(step.entries.map((e) => session.indexOf(e.batch, e.server)))?.entries ?? [];
  };
  history.push(step);
  flash(`Removed ${formatFiles(removed.entries.length)} ${DOT} ${UNDO_KEY} restores`);
}

/** Take files off the page; their per-file state rides along for undo. */
function removeFiles(indices) {
  if (loupe?.open && indices.includes(loupe.state?.index)) closeLoupe();
  const gone = session.remove(indices);
  if (!gone) return null;
  for (const e of gone.entries) {
    e.extra = {
      preview: stage.previews.get(e.index), state: previewState.get(e.index),
      overrides: overrides.files.get(e.index), applied: applied.files.get(e.index),
    };
  }
  const selected = stage.selection;
  remapPage(gone.remap);
  if (compartment.open && compartment.scope.type === 'file') {
    const j = gone.remap(compartment.scope.index);
    if (j < 0) closeScope();
    else compartment.show({ type: 'file', index: j });
  } else if (selected?.type === 'group' && session.gCount[selected.group] === 0) {
    clearSelection();
  }
  for (const b of new Set(gone.entries.map((e) => e.batch))) syncRemoved(b);
  uiTick();
  return gone;
}

function restoreFiles(entries) {
  const back = session.restore(entries);
  if (!back) return;
  remapPage(back.remap, back.entries.map((e) => e.index));
  for (const e of back.entries) {
    const x = e.extra || {};
    if (x.overrides) overrides.files.set(e.index, x.overrides);
    if (x.applied) applied.files.set(e.index, x.applied);
    if (x.state) previewState.set(e.index, x.state);
    if (x.preview) stage.setPreview(e.index, x.preview);
  }
  if (compartment.open && compartment.scope.type === 'file') compartment.show({ type: 'file', index: back.remap(compartment.scope.index) });
  for (const b of new Set(back.entries.map((e) => e.batch))) syncRemoved(b);
  settingsChanged();
  flash(`Restored ${formatFiles(back.entries.length)}`);
  uiTick();
}

/** State the page keys by file index follows a removal or a restore. */
function remapPage(remap, restored = []) {
  const remapKeys = (map) => {
    const next = new Map();
    for (const [k, v] of map) {
      const j = remap(k);
      if (j >= 0) next.set(j, v);
    }
    return next;
  };
  previewState = remapKeys(previewState);
  const jobs = remapKeys(previewJobs);
  previewJobs.clear();
  for (const [k, v] of jobs) previewJobs.set(k, v);
  overrides.files = remapKeys(overrides.files);
  applied.files = remapKeys(applied.files);
  stage.remap(remap, restored);
  namePages.clear();
  settingsChanged();
  syncOptions();
}

/** Tell the server which files of a session the page removed (archive, totals, reattach). */
function syncRemoved(batch) {
  if (batch.kind !== 'session' || !batch.id) return;
  authed(() => api.setRemoved(batch.id, [...batch.parked.keys()])).catch((err) => flash(err.message || 'Remove failed'));
}

function undoStep() {
  const step = history.undo();
  if (step?.label === 'clear') flash(`Restored ${formatFiles(session.count)}`);
}

function redoStep() {
  const step = history.redo();
  if (step?.label === 'clear') flash(`Cleared ${DOT} ${UNDO_KEY} restores`);
  else if (step?.label === 'remove') flash(`Removed ${formatFiles(step.entries.length)}`);
}

function swapSession(next, nextOverrides, nextApplied = nextOverrides.clone()) {
  session.listeners.delete(scheduleUi);
  session = next;
  session.subscribe(scheduleUi);
  overrides = nextOverrides;
  applied = nextApplied;
  previewState.clear();
  previewJobs.clear();
  namePages.clear();
  stage.session = next;
  compartment.session = next;
  compartment.overrides = nextOverrides;
  compartment.forget();
  stage.reset();
  next.allDirty = true;
  dom.slab.classList.toggle('has-files', next.count > 0);
  rememberSessions();
  settingsChanged();
  uiTick();
}

// ---- keyboard -----------------------------------------------------------------------------

function globalKeys(e) {
  const mod = e.ctrlKey || e.metaKey;
  const key = e.key.toLowerCase();
  const inFilter = !!e.target.closest?.('.c-filter');
  const typing = e.target.matches?.('input, textarea');
  if (loupe?.open || loupeWant) {
    // The loupe owns the keys while it is held: ←/→ move the divider, Esc lets go.
    if (e.key === 'ArrowLeft' || e.key === 'ArrowRight') {
      e.preventDefault();
      loupe?.nudge(e.key === 'ArrowLeft' ? -1 : 1, e.shiftKey);
    } else if (e.key === 'Escape') {
      e.preventDefault();
      closeLoupe();
    } else if (e.key === ' ') {
      e.preventDefault();
    }
    return;
  }
  if (mod && key === 'o') {
    e.preventDefault();
    (e.shiftKey ? dom.folder : dom.picker).click();
  } else if (mod && e.key === ',') {
    e.preventDefault();
    toggleSettings();
  } else if (mod && (key === 'k' || key === 'f') && !e.shiftKey) {
    if (session.count === 0) return;
    e.preventDefault();
    if (filterOpen && compartment.scope?.type === 'filter') compartment.focusFilter();
    else openFilter();
  } else if (mod && key === 's') {
    e.preventDefault();
    if (stage.selection?.type === 'file') downloadFile(stage.selection.index);
    else if (canDownloadAll()) downloadAll();
  } else if (mod && ((key === 'z' && e.shiftKey) || key === 'y') && !typing) {
    if (history.canRedo) {
      e.preventDefault();
      redoStep();
    }
  } else if (mod && key === 'z' && !typing) {
    if (history.canUndo) {
      e.preventDefault();
      undoStep();
    }
  } else if (mod && key === 'a' && !typing && session.count > 0) {
    e.preventDefault();
    toggleSettings('all');
  } else if ((e.key === 'Delete' || (MAC && e.key === 'Backspace')) && !typing && !e.target.closest?.('.compartment')) {
    e.preventDefault();
    deleteSelected();
  } else if (e.key === ' ' && !typing && !e.repeat && !e.target.closest?.('button, a, .compartment')) {
    const index = stage.hoverIndex >= 0 ? stage.hoverIndex : stage.selection?.type === 'file' ? stage.selection.index : -1;
    if (index >= 0 && isVisual(index)) {
      e.preventDefault();
      openLoupe(index, stage.pointerX);
    }
  } else if (e.key === 'Escape' && (!typing || inFilter)) {
    escape();
  }
}

/** Escape: compartment → selection → filter → full screen, one step per press. */
function escape() {
  if (compartment.open && compartment.scope.type !== 'filter') closeScope();
  else if (stage.selection) {
    stage.select(null);
    syncOptions();
  } else if (filterOpen) closeFilter();
  else if (zoomed) setZoom(false);
}

function listKeys(e) {
  stage.focused = true;
  if (session.count === 0) {
    if (e.key === 'Enter' || e.key === ' ') {
      e.preventDefault();
      dom.picker.click();
    }
    return;
  }
  const sel = stage.selection?.type === 'file' ? stage.selection.index : -1;
  const moves = { ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1] };
  if (moves[e.key]) {
    e.preventDefault();
    const next = stage.neighbour(sel, ...moves[e.key]);
    if (next >= 0) selectFile(next);
  } else if (e.key === 'Home' || e.key === 'End') {
    e.preventDefault();
    selectFile(e.key === 'Home' ? 0 : session.count - 1);
  } else if (e.key === 'Enter' && sel >= 0) {
    e.preventDefault();
    downloadFile(sel);
  }
}

// ---- status, accessibility ----------------------------------------------------------------

/**
 * Transient message: the bottom-left slot for 2.4 s with a 120 ms cross-fade; in IDLE it
 * replaces the hint line; the loupe holds it until it closes. Screen readers hear it too.
 */
let messageTimer = 0;
function flash(text) {
  announce(text);
  if (loupe?.open || loupeWant) {
    heldMessage = text;
    return;
  }
  clearTimeout(messageTimer);
  if (session.count === 0) {
    delete dom.hint.dataset.home;
    dom.hint.textContent = text;
    stage.layoutTitle();
    messageTimer = setTimeout(setIdleHint, MESSAGE_MS);
    return;
  }
  stage.showMessage(text, MESSAGE_MS);
  // The Download action yields while the message shows and returns after it.
  messageTimer = setTimeout(uiTick, MESSAGE_MS + 20);
  uiTick();
}

// ---- SPLIT_LOUPE ----------------------------------------------------------------------

function isVisual(i) {
  return i >= 0 && i < session.count && VISUAL_GROUPS.has(groupOf(session.cells[i]));
}

/**
 * Hold Space over (or with the selection on) a visual file: original left, result right. The
 * original is the page's own copy when it has one; scores come from the server's engine, else
 * the quality worker computes them off this thread.
 */
async function openLoupe(index, pointerX) {
  if (loupe?.open || loupeWant) return;
  const v = session.cells[index];
  const name = session.names[index] || `File ${formatCount(index + 1)}`;
  if (stateOf(v) < DONE) {
    flash(`${name} ${DOT} still compressing`);
    return;
  }
  if (valueOf(v) === ERROR_VALUE && stateOf(v) === FINAL) {
    flash(`${name} ${DOT} ${session.messages[index] || 'Failed'}`);
    return;
  }
  const want = { index };
  loupeWant = want;
  const loc = session.locate(index);
  const { batch, server } = loc;
  const video = groupOf(v) === 2;
  const optimal = stateOf(v) === FINAL;
  try {
    if (!loupe) {
      const { LoupeView } = await import('./js/loupe-view.js');
      loupe = new LoupeView({ host: dom.stage, stage });
      loupe.onClosed = loupeClosed;
      stage.loupe = loupe;
      stage.animate((dt) => loupe.step(dt));
    }
    const originalBlob = session.files[index] || (batch.id ? await authed(() => api.fileBlob(batch.id, server, { original: true })) : null);
    const local = batch.kind === 'single' ? batch.result : batch.local?.get(server);
    const outputBlob = optimal ? originalBlob : local?.blob || (batch.id ? await authed(() => api.fileBlob(batch.id, server)) : null);
    const [original, output] = await Promise.all([originalBlob && decodeFull(originalBlob, video), outputBlob && decodeFull(outputBlob, video)]);
    if (loupeWant !== want) {
      original?.close?.();
      output?.close?.();
      return;
    }
    if (!original || !output) {
      original?.close?.();
      output?.close?.();
      loupeWant = null;
      flash(`${name} ${DOT} this browser cannot show ${(extensionOf(name) || 'this file').toUpperCase()}`);
      return;
    }
    const i = session.indexOf(batch, server);
    if (i < 0) {
      loupeWant = null;
      return;
    }
    const before = session.sizes[i];
    const after = optimal ? before : session.outs[i] >= 0 ? session.outs[i] : (local?.compressed ?? -1);
    const known = optimal ? 100 : (session.scores[i] ?? null);
    loupeWant = null;
    dom.stage.classList.add('loupe-open');
    loupe.show({ index: i, original, output, from: stage.fileRect(i), before, after, score: known, pointerX, motion: !reduced.matches });
    if (known === null) scoreInWorker(original, output, batch, server);
  } catch (err) {
    if (loupeWant === want) loupeWant = null;
    flash(err.message || 'Loupe failed');
  }
}

function closeLoupe() {
  loupeWant = null;
  if (loupe?.open) loupe.close();
}

function loupeClosed() {
  dom.stage.classList.remove('loupe-open');
  stage.invalidate();
  if (heldMessage) {
    const text = heldMessage;
    heldMessage = '';
    flash(text);
  }
}

/** Compute missing SSIMULACRA2 scores in a worker. */
async function scoreInWorker(original, output, batch, server) {
  if (typeof Worker !== 'function' || typeof OffscreenCanvas !== 'function') return;
  if (!qualityWorker) {
    qualityWorker = new Worker(new URL('./js/quality-worker.js', import.meta.url), { type: 'module' });
    qualityWorker.onmessage = (e) => {
      const job = qualityJobs.get(e.data.id);
      qualityJobs.delete(e.data.id);
      if (!job || !Number.isFinite(e.data.score)) return;
      if (job.session !== session) return;
      const score = Math.round(e.data.score * 10) / 10;
      session.scoreFor(job.batch, job.server, score);
      const i = session.indexOf(job.batch, job.server);
      if (i >= 0) loupe?.setScore(i, score);
    };
  }
  const id = `${batch.id || 'single'}:${server}:${performance.now()}`;
  qualityJobs.set(id, { session, batch, server });
  const [a, b] = await Promise.all([createImageBitmap(original), createImageBitmap(output)]);
  qualityWorker.postMessage({ id, original: a, output: b }, [a, b]);
}

function announce(text) {
  dom.live.textContent = text;
}

const optionId = (i) => `file-${i}`;

function describe(i) {
  const v = session.cells[i];
  const name = session.names[i] || `File ${formatCount(i + 1)}`;
  const size = session.sizes[i];
  const sizes = size >= 0 ? formatBytes(size) : '';
  switch (stateOf(v)) {
    case ACTIVE:
      return `${name}, ${sizes}, compressing ${valueOf(v)}%`;
    case DONE: {
      const out = session.outs[i] >= 0 ? session.outs[i] : size * (1 - valueOf(v) / 100);
      return `${name}, ${sizes} ${ARROW} ${formatBytes(out)}, ${formatChange(size, out)}`;
    }
    case FINAL:
      return valueOf(v) === ERROR_VALUE ? `${name}, error: ${session.messages[i] || 'failed'}` : `${name}, ${sizes}, already optimal`;
    default:
      return `${name}, ${sizes}, queued`;
  }
}

/** Visually hidden options mirror the files (all of them up to 100, else the groups + selection). */
function syncOptions() {
  const box = dom.files;
  const want = new Map();
  if (session.count <= TILE_LIMIT) {
    for (let i = 0; i < session.count; i += 1) want.set(optionId(i), describe(i));
  } else {
    for (const g of session.groups) {
      const group = schema.groupByIndex(g.id);
      const t = session.groupTotals(g.id);
      want.set(`group-${g.id}`, `${formatCount(g.count)} ${group ? group.name : 'files'}, ${formatCount(t.finished)} done, ${formatBytes(t.inTotal)} ${ARROW} ${formatBytes(t.after)}`);
    }
    if (stage.selection?.type === 'file') want.set(optionId(stage.selection.index), describe(stage.selection.index));
  }
  for (const child of [...box.children]) if (!want.has(child.id)) child.remove();
  for (const [id, text] of want) {
    let o = document.getElementById(id);
    if (!o) {
      o = document.createElement('div');
      o.id = id;
      o.setAttribute('role', 'option');
      box.append(o);
    }
    if (o.textContent !== text) o.textContent = text;
    o.setAttribute('aria-selected', String(stage.selection?.type === 'file' && id === optionId(stage.selection.index)));
  }
  box.setAttribute('aria-label', session.count === 0 ? 'Drop files, paste or press Enter to browse' : `${formatFiles(session.count)}`);
  if (session.count === 0) box.removeAttribute('aria-activedescendant');
}

function announceLayout() {
  syncOptions();
}

/**
 * The overlay (listbox text, download label, upload line, compartment header) follows the
 * session's events at most 4× a second; nothing runs while the page is idle.
 */
let uiTimer = 0;
let uiLast = 0;
function scheduleUi() {
  if (uiTimer) return;
  uiTimer = setTimeout(uiTick, Math.max(0, UI_TICK_MS - (performance.now() - uiLast)));
}

function uiTick() {
  clearTimeout(uiTimer);
  uiTimer = 0;
  uiLast = performance.now();
  schedulePreviews();
  syncOptions();
  // Upload progress: one hairline along the stage's bottom edge.
  const uploading = session.batches.filter((b) => b.phase === 'uploading');
  if (uploading.length > 0) {
    const sent = uploading.reduce((a, b) => a + b.sent, 0);
    const total = uploading.reduce((a, b) => a + b.total, 0) || 1;
    dom.upload.hidden = false;
    dom.upload.style.setProperty('--p', String(Math.min(1, sent / total)));
    dom.upload.setAttribute('aria-valuenow', String(Math.round((100 * sent) / total)));
  } else {
    dom.upload.hidden = true;
  }
  // Download action, top right (hidden while a transient message shows).
  const messageOn = stage.messageShowing;
  let label = '';
  const only = session.count === 1 ? session.batchOf(0) : null;
  if (only?.kind === 'single' && session.canDownload(0)) {
    const result = only.result;
    label = `${shareable(result) ? 'Save' : 'Download'} ${DOT} ${formatBytes(result.compressed)}`;
  } else if (only && session.canDownload(0)) {
    // One file left of a session (the rest removed): its own output.
    label = session.outs[0] >= 0 ? `Download ${DOT} ${formatBytes(session.outs[0])}` : 'Download';
  } else if (session.count > 1 && canDownloadAll()) {
    const n = session.finishedCount - session.errorCount;
    label = n > 0 ? `Download all ${DOT} ${formatFiles(n)}` : '';
  }
  if (only && label && session.outputNames[0]) label += ` ${DOT} ${session.outputNames[0]}`;
  if (only) loadResultName(0);
  else if (compartment.scope?.type === 'file') loadResultName(compartment.scope.index);
  const hidden = !label || messageOn;
  const empty = session.count === 0;
  const zonesChanged = empty !== dom.addFiles.hidden || hidden !== dom.download.hidden || (label && dom.download.textContent !== label);
  dom.addFiles.hidden = empty;
  dom.download.hidden = hidden;
  if (label && dom.download.textContent !== label) dom.download.title = dom.download.textContent = label;
  if (zonesChanged) updateZones();
  compartment.refresh();
  if (session.count === 0) dom.slab.classList.remove('has-files');
}

boot();
