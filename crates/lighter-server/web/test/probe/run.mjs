#!/usr/bin/env node
// Run the actual web interface in a headless browser with a scripted local server.
// Use the Chrome DevTools Protocol to collect these measurements
// for each case.
//
//   fps            frames per second while jobs run (requestAnimationFrame callbacks)
//   JS p50/p99     main-thread time of every animation-frame callback in a frame, summed
//   renderer       the page's renderer process CPU, in cores (SystemInfo.getProcessInfo)
//   idle frames    frames after the session finished and settled (N2: 0)
//
// Usage: node test/probe/run.mjs [--gpu] [--cases develop1,develop24,mosaic,idle]
//          [--sizes s1,s2,m1] [--measure 5] [--warmup 2] [--json out.json] [--no-assert]
//          [--profile-dir DIR] [--flags "--extra --browser --flags"] [--web DIR]
//          [--cpuprofile DIR] [--shot DIR]
//
// Without --gpu the browser runs with --disable-gpu, so the page picks Canvas 2D by itself (the
// no-GPU path). With --gpu it gets the hardware adapter and must pick WebGPU. Exits 1 when a
// budget is missed, unless --no-assert. --web serves another copy of web/ (before/after runs).
// --cpuprofile samples the page's JavaScript during each measure window, writes the profiles to
// DIR and prints the functions with the most self time. --shot saves a PNG of the page at the end
// of each measure window and once it has settled (`<size>-<case>-live.png`, `-rest.png`).

import { mkdir, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { ACTIVE, DONE, FINAL, ERROR_VALUE } from '../../js/cells.js';
import { findBrowser, launch, sleep } from './cdp.mjs';
import { ScriptedSession, startMockServer } from './mock-server.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const WEB = path.resolve(HERE, '../..');
const FONTS = path.resolve(WEB, '../../../assets/fonts');

/** N13 (Canvas 2D while jobs run) and N2 (idle). */
const BUDGET = { fps: 59.4, jsP99: 12, rendererCores: 1, idleFrames: 0 };
const SETTLE_TIMEOUT_MS = 10000;
const QUIET_MS = 500;
const IDLE_WINDOW_MS = 3000;

/** Viewport, device pixel ratio and whether the slab fills the window (`+`). */
const SIZES = {
  s1: { label: '920 × 336 @1x', width: 1280, height: 800, dpr: 1, zoom: false },
  s2: { label: '920 × 336 @2x', width: 1280, height: 800, dpr: 2, zoom: false },
  m1: { label: '1920 × 1080 @1x', width: 1960, height: 1120, dpr: 1, zoom: true },
};

/** Finish `perMs` files per millisecond in order, keeping `active` files running ahead of them. */
function frontier(perMs, active) {
  let next = 0;
  return (s, ms) => {
    const target = Math.min(s.count, Math.floor(ms * perMs));
    for (; next < target; next += 1) s.set(next, DONE, 20 + (s.hashes[next] % 60));
    for (let i = next; i < Math.min(s.count, next + active); i += 1) s.set(i, ACTIVE, 50);
  };
}

const SCENARIOS = {
  idle: { what: 'empty slab, no session', session: null, tier: 'idle' },
  fixed: {
    what: 'one active PDF at a fixed 35% with no preview or progress updates',
    session: () => new ScriptedSession({ id: 'probe-fixed', count: 1, group: 1, ext: 'pdf', initial: () => ({ state: ACTIVE, value: 35 }) }),
    tier: 'single',
  },
  develop1: {
    what: 'one image developing, front at 1 %',
    session: () => new ScriptedSession({ id: 'probe-develop1', count: 1, initial: () => ({ state: ACTIVE, value: 1 }) }),
    tier: 'single',
    previews: 1,
  },
  develop24: {
    what: '24 images developing, fronts 2–39 %',
    session: () => new ScriptedSession({ id: 'probe-develop24', count: 24, initial: (i) => ({ state: ACTIVE, value: 2 + Math.round((37 * i) / 23) }) }),
    tier: 'grid',
    previews: 24,
  },
  docs: {
    what: '12 finished documents, one failed (a still frame, for --shot comparisons)',
    session: () => new ScriptedSession({ id: 'probe-docs', count: 12, group: 1, ext: 'pdf', initial: (i) => (i === 5 ? { state: FINAL, value: ERROR_VALUE } : { state: DONE, value: 30 + i }) }),
    tier: 'grid',
    still: true,
  },
  mosaic: {
    what: '1,000,000 files, 2,000 finishing per 16 ms',
    session: () => new ScriptedSession({ id: 'probe-mosaic', count: 1_000_000, advance: frontier(125, 31) }),
    tier: 'mosaic',
  },
};

// Installed before any page script: times every animation-frame callback and counts long tasks.
const INSTRUMENT = `(() => {
  const raf = window.requestAnimationFrame.bind(window);
  const P = { calls: [], long: 0 };
  P.reset = () => { P.calls = []; P.long = 0; };
  window.requestAnimationFrame = (cb) => raf((ts) => {
    const t0 = performance.now();
    try { cb(ts); } finally { P.calls.push(ts, performance.now() - t0); }
  });
  try {
    new PerformanceObserver((l) => { P.long += l.getEntries().length; }).observe({ type: 'longtask' });
  } catch {}
  P.read = () => ({
    calls: P.calls.slice(),
    long: P.long,
    animations: document.getAnimations().filter((a) => a.playState === 'running').length,
    renderer: document.documentElement.dataset.renderer || '',
    tier: document.getElementById('stage')?.dataset.tier || '',
  });
  window.__probe = P;
})();`;

function parseArgs(argv) {
  const o = { gpu: false, cases: ['idle', 'develop1', 'develop24', 'mosaic'], sizes: ['s1', 's2', 'm1'], measure: 5, warmup: 2, json: null, assert: true, profileDir: undefined, flags: [], web: WEB, cpuprofile: null, shot: null };
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    const next = () => argv[++i];
    if (a === '--gpu') o.gpu = true;
    else if (a === '--cases') o.cases = next().split(',');
    else if (a === '--sizes') o.sizes = next().split(',');
    else if (a === '--measure') o.measure = Number(next());
    else if (a === '--warmup') o.warmup = Number(next());
    else if (a === '--json') o.json = next();
    else if (a === '--no-assert') o.assert = false;
    else if (a === '--profile-dir') o.profileDir = next();
    else if (a === '--flags') o.flags = next().split(/\s+/).filter(Boolean);
    else if (a === '--web') o.web = path.resolve(next());
    else if (a === '--cpuprofile') o.cpuprofile = path.resolve(next());
    else if (a === '--shot') o.shot = path.resolve(next());
    else throw new Error(`unknown argument ${a}`);
  }
  for (const c of o.cases) if (!SCENARIOS[c]) throw new Error(`unknown case ${c}`);
  for (const s of o.sizes) if (!SIZES[s]) throw new Error(`unknown size ${s}`);
  return o;
}

const pct = (sorted, q) => (sorted.length ? sorted[Math.min(sorted.length - 1, Math.floor(q * sorted.length))] : 0);

/** Frames (callbacks grouped by their timestamp) and their summed JS time. */
function frames(calls) {
  const byTs = new Map();
  for (let i = 0; i < calls.length; i += 2) byTs.set(calls[i], (byTs.get(calls[i]) || 0) + calls[i + 1]);
  const ts = [...byTs.keys()].sort((a, b) => a - b);
  const js = [...byTs.values()].sort((a, b) => a - b);
  const gaps = [];
  for (let i = 1; i < ts.length; i += 1) gaps.push(ts[i] - ts[i - 1]);
  gaps.sort((a, b) => a - b);
  return { ts, js, gaps };
}

function cpuDelta(before, after, seconds) {
  const by = new Map(before.map((p) => [p.id, p]));
  let renderer = 0;
  let gpu = 0;
  let browser = 0;
  for (const p of after) {
    const d = p.cpuTime - (by.get(p.id)?.cpuTime ?? 0);
    if (p.type === 'renderer') renderer = Math.max(renderer, d);
    else if (p.type === 'GPU') gpu += d;
    else if (p.type === 'browser') browser += d;
  }
  return { renderer: renderer / seconds, gpu: gpu / seconds, browser: browser / seconds };
}

async function runCase(browser, server, scenarioName, sizeName, opts) {
  const sc = SCENARIOS[scenarioName];
  const size = SIZES[sizeName];
  const session = sc.session ? sc.session() : null;
  server.session = session;
  const previewsBefore = server.stats.previews;
  const page = await browser.newPage();
  const errors = page.collectErrors();
  try {
    await page.send('Page.enable');
    await page.send('Runtime.enable');
    await page.send('Emulation.setFocusEmulationEnabled', { enabled: true });
    await page.send('Emulation.setDeviceMetricsOverride', {
      width: size.width,
      height: size.height,
      deviceScaleFactor: size.dpr,
      mobile: false,
      screenWidth: 1920,
      screenHeight: 1080,
    });
    const seed = session ? `try { sessionStorage.setItem('lighter.sessions', ${JSON.stringify(JSON.stringify([session.id]))}); } catch {}` : '';
    await page.send('Page.addScriptToEvaluateOnNewDocument', { source: `${INSTRUMENT}\n${seed}` });
    await page.send('Page.navigate', { url: server.url });
    const want = opts.gpu ? 'webgpu' : 'canvas2d';
    const got = await page.waitFor('window.__probe && document.documentElement.dataset.renderer', 20000, 'a renderer');
    if (got !== want) throw new Error(`page picked ${got}, expected ${want}`);
    const adapter = opts.gpu
      ? await page.eval(`navigator.gpu.requestAdapter({ powerPreference: 'low-power' }).then((a) => (a ? [a.info.vendor, a.info.architecture, a.info.description, a.info.isFallbackAdapter ? 'fallback' : 'hardware'].filter(Boolean).join(' / ') : 'none'))`)
      : '';
    await page.waitFor(`document.getElementById('stage').dataset.tier === ${JSON.stringify(sc.tier)}`, 30000, `tier ${sc.tier}`);
    if (size.zoom) await page.eval(`document.querySelector('.dots [data-action=zoom]').click(), true`);
    const slab = await page.eval(`(() => { const r = document.getElementById('stage').getBoundingClientRect(); const c = document.getElementById('canvas'); return [Math.round(r.width), Math.round(r.height), c.width, c.height]; })()`);
    if (sc.previews) {
      const until = Date.now() + 30000;
      while (server.stats.previews - previewsBefore < sc.previews) {
        if (Date.now() > until) throw new Error(`only ${server.stats.previews - previewsBefore} of ${sc.previews} previews were asked for`);
        await sleep(50);
      }
    }
    session?.start();
    await sleep(opts.warmup * 1000);

    if (opts.cpuprofile) {
      await page.send('Profiler.enable');
      await page.send('Profiler.setSamplingInterval', { interval: 250 });
      await page.send('Profiler.start');
    }
    await page.eval('__probe.reset(), true');
    const cpu0 = await browser.processes();
    const t0 = performance.now();
    await sleep(opts.measure * 1000);
    const live = await page.eval('__probe.read()');
    const seconds = (performance.now() - t0) / 1000;
    const cpu = cpuDelta(cpu0, await browser.processes(), seconds);
    let hot = null;
    if (opts.cpuprofile) {
      const { profile } = await page.send('Profiler.stop');
      await writeFile(path.join(opts.cpuprofile, `${sizeName}-${scenarioName}.cpuprofile`), JSON.stringify(profile));
      hot = selfTime(profile, 12);
    }
    const shot = async (what) => {
      if (!opts.shot) return;
      const { data } = await page.send('Page.captureScreenshot', { format: 'png' });
      await writeFile(path.join(opts.shot, `${sizeName}-${scenarioName}-${what}.png`), Buffer.from(data, 'base64'));
    };
    await shot('live');
    const f = frames(live.calls);
    const span = f.ts.length > 1 ? (f.ts.at(-1) - f.ts[0]) / 1000 : seconds;

    // Finish the session, wait until the page stops asking for frames, then count idle frames.
    let settleMs = 0;
    if (session) {
      const end = performance.now();
      session.finish();
      let last = -1;
      let quietSince = performance.now();
      for (;;) {
        await sleep(100);
        const n = await page.eval('__probe.calls.length');
        const now = performance.now();
        if (n !== last) {
          last = n;
          quietSince = now;
        } else if (now - quietSince >= QUIET_MS && session.settled) break;
        if (now - end > SETTLE_TIMEOUT_MS) break;
      }
      settleMs = Math.round(quietSince - end);
    } else {
      await sleep(1000);
    }
    await shot('rest');
    await page.eval('__probe.reset(), true');
    await sleep(IDLE_WINDOW_MS);
    const idle = await page.eval('__probe.read()');
    const idleFrames = frames(idle.calls).ts.length;

    return {
      renderer: live.renderer,
      scenario: scenarioName,
      size: sizeName,
      label: size.label,
      slab,
      fps: f.ts.length > 1 ? (f.ts.length - 1) / span : 0,
      frames: f.ts.length,
      gapP99: pct(f.gaps, 0.99),
      gapMax: f.gaps.at(-1) || 0,
      jsP50: pct(f.js, 0.5),
      jsP99: pct(f.js, 0.99),
      jsMax: f.js.at(-1) || 0,
      longTasks: live.long,
      cpu,
      settleMs,
      idleFrames,
      idleAnimations: idle.animations,
      errors: errors.slice(0, 5),
      adapter,
      hot,
    };
  } finally {
    await page.close();
    server.session = null;
  }
}

/** The functions with the most self time in a V8 CPU profile, as [name, ms] pairs. */
function selfTime(profile, top) {
  const byId = new Map(profile.nodes.map((n) => [n.id, n]));
  const ms = new Map();
  for (let i = 0; i < profile.samples.length; i += 1) {
    const { callFrame: c } = byId.get(profile.samples[i]);
    const key = `${c.functionName || '(anonymous)'} ${c.url ? `${path.basename(c.url)}:${c.lineNumber + 1}` : ''}`.trim();
    ms.set(key, (ms.get(key) || 0) + (profile.timeDeltas[i] || 0) / 1000);
  }
  return [...ms].sort((a, b) => b[1] - a[1]).slice(0, top);
}

function verdicts(r, gpu) {
  const miss = [];
  if (r.idleFrames > BUDGET.idleFrames || r.idleAnimations > 0) miss.push(`idle frames ${r.idleFrames}, running animations ${r.idleAnimations}`);
  if (r.errors.length > 0) miss.push(`page errors: ${r.errors.join(' | ')}`);
  if (!SCENARIOS[r.scenario].still && r.scenario !== 'idle') {
    if (r.fps < BUDGET.fps) miss.push(`fps ${r.fps.toFixed(1)}`);
    if (!gpu && r.jsP99 > BUDGET.jsP99) miss.push(`JS p99 ${r.jsP99.toFixed(1)} ms`);
    if (!gpu && r.cpu.renderer >= BUDGET.rendererCores) miss.push(`renderer ${r.cpu.renderer.toFixed(2)} cores`);
  }
  return miss;
}

function row(r, miss) {
  const f = (v, d = 1) => (Number.isFinite(v) ? v.toFixed(d) : '-');
  return [
    r.renderer.padEnd(8),
    r.scenario.padEnd(9),
    r.label.padEnd(16),
    `${f(r.fps)} fps`.padStart(9),
    `gap p99 ${f(r.gapP99)}`.padStart(13),
    `JS ${f(r.jsP50)} / ${f(r.jsP99)} / ${f(r.jsMax)} ms`.padStart(24),
    `renderer ${f(r.cpu.renderer, 2)}`.padStart(14),
    `gpu ${f(r.cpu.gpu, 2)}`.padStart(9),
    `long ${r.longTasks}`.padStart(7),
    `settle ${r.settleMs} ms`.padStart(15),
    `idle ${r.idleFrames}`.padStart(7),
    miss.length ? `MISS: ${miss.join('; ')}` : 'ok',
  ].join('  ');
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  for (const dir of [opts.shot, opts.cpuprofile, opts.profileDir]) if (dir) await mkdir(dir, { recursive: true });
  const server = await startMockServer({ webRoot: opts.web, fontsDir: FONTS });
  const executable = findBrowser();
  const gpuFlags = opts.gpu ? ['--enable-unsafe-webgpu', '--ignore-gpu-blocklist'] : ['--disable-gpu'];
  const flags = [...gpuFlags, '--disable-renderer-backgrounding', '--disable-background-timer-throttling', '--disable-backgrounding-occluded-windows', ...opts.flags];
  const results = [];
  let failed = 0;
  let browser = null;
  try {
    browser = await launch(executable, flags, opts.profileDir);
    console.log(`probe: ${path.basename(executable)} ${opts.gpu ? 'with GPU (WebGPU expected)' : '--disable-gpu (Canvas 2D expected)'}, ${opts.measure} s per case`);
    let lastAdapter = '';
    for (const sizeName of opts.sizes) {
      for (const name of opts.cases) {
        let r;
        try {
          r = await runCase(browser, server, name, sizeName, opts);
        } catch (err) {
          failed += 1;
          console.log(`${name} ${SIZES[sizeName].label}: FAILED ${err.message}`);
          continue;
        }
        const miss = verdicts(r, opts.gpu);
        if (miss.length) failed += 1;
        r.miss = miss;
        results.push(r);
        if (r.adapter && r.adapter !== lastAdapter) console.log(`adapter: ${(lastAdapter = r.adapter)}`);
        console.log(row(r, miss));
        if (r.hot) for (const [name, ms] of r.hot) console.log(`    ${ms.toFixed(0).padStart(6)} ms  ${name}`);
      }
    }
  } finally {
    await browser?.close();
    await server.close();
  }
  if (opts.json) await writeFile(opts.json, JSON.stringify({ browser: executable, gpu: opts.gpu, budget: BUDGET, results }, null, 2));
  if (failed && opts.assert) {
    console.log(`probe: ${failed} case(s) missed a budget`);
    process.exitCode = 1;
  }
}

main().catch((err) => {
  console.error(err);
  process.exitCode = 1;
});
