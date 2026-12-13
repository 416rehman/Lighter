// A small Chrome DevTools Protocol client for the probe: launches a Chromium browser (Edge,
// Chrome or Chromium) headless with remote debugging and talks to it over its WebSocket.

import { spawn } from 'node:child_process';
import { existsSync } from 'node:fs';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';

const CANDIDATES = {
  win32: [
    'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe',
    'C:/Program Files/Microsoft/Edge/Application/msedge.exe',
    'C:/Program Files/Google/Chrome/Application/chrome.exe',
    'C:/Program Files (x86)/Google/Chrome/Application/chrome.exe',
  ],
  darwin: [
    '/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge',
    '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
    '/Applications/Chromium.app/Contents/MacOS/Chromium',
  ],
  linux: ['/usr/bin/microsoft-edge', '/usr/bin/google-chrome', '/usr/bin/chromium', '/usr/bin/chromium-browser', '/snap/bin/chromium'],
};

/** The browser to drive: `LIGHTER_PROBE_BROWSER`, else the first installed Chromium. */
export function findBrowser() {
  const explicit = process.env.LIGHTER_PROBE_BROWSER;
  if (explicit) return explicit;
  const found = (CANDIDATES[process.platform] || CANDIDATES.linux).find((p) => existsSync(p));
  if (!found) throw new Error('no Chromium browser found; set LIGHTER_PROBE_BROWSER to its executable');
  return found;
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

/**
 * Start `executable` headless with `flags` in a fresh profile under `parent` (the OS temp
 * folder when omitted). Resolves to a connected `Browser`; `close()` ends the process and
 * deletes the profile.
 */
export async function launch(executable, flags, parent = os.tmpdir()) {
  const profile = await mkdtemp(path.join(parent, 'lighter-probe-'));
  const args = [
    '--headless=new',
    '--remote-debugging-port=0',
    `--user-data-dir=${profile}`,
    '--no-first-run',
    '--no-default-browser-check',
    '--disable-extensions',
    '--disable-background-networking',
    '--disable-component-update',
    '--disable-sync',
    '--disable-default-apps',
    '--mute-audio',
    '--hide-scrollbars',
    ...flags,
    'about:blank',
  ];
  const child = spawn(executable, args, { stdio: ['ignore', 'ignore', 'pipe'] });
  let stderr = '';
  child.stderr.on('data', (d) => {
    stderr = (stderr + d).slice(-4000);
  });
  const portFile = path.join(profile, 'DevToolsActivePort');
  let endpoint = null;
  for (let i = 0; i < 300 && !endpoint; i += 1) {
    if (child.exitCode !== null) break;
    try {
      const [port, wsPath] = (await readFile(portFile, 'utf8')).trim().split('\n');
      if (port && wsPath) endpoint = `ws://127.0.0.1:${port}${wsPath}`;
    } catch {
      await sleep(50);
    }
  }
  if (!endpoint) {
    child.kill();
    await rm(profile, { recursive: true, force: true }).catch(() => {});
    throw new Error(`browser did not start: ${stderr.trim() || `exit ${child.exitCode}`}`);
  }
  const browser = new Browser(endpoint, child, profile);
  await browser.open();
  return browser;
}

export class Browser {
  constructor(endpoint, child, profile) {
    this.endpoint = endpoint;
    this.child = child;
    this.profile = profile;
    this.nextId = 1;
    this.pending = new Map();
    this.listeners = new Set();
  }

  open() {
    return new Promise((resolve, reject) => {
      const ws = new WebSocket(this.endpoint);
      ws.binaryType = 'arraybuffer';
      ws.onopen = () => resolve();
      ws.onerror = (e) => reject(new Error(`CDP connection failed: ${e.message || e.type}`));
      ws.onclose = () => {
        for (const { reject: fail } of this.pending.values()) fail(new Error('CDP connection closed'));
        this.pending.clear();
      };
      ws.onmessage = (e) => {
        const msg = JSON.parse(typeof e.data === 'string' ? e.data : Buffer.from(e.data).toString('utf8'));
        if (msg.id !== undefined) {
          const p = this.pending.get(msg.id);
          if (!p) return;
          this.pending.delete(msg.id);
          if (msg.error) p.reject(new Error(`${p.method}: ${msg.error.message}`));
          else p.resolve(msg.result);
          return;
        }
        for (const fn of this.listeners) fn(msg);
      };
      this.ws = ws;
    });
  }

  /** Send a command to the browser, or to an attached target when `sessionId` is given. */
  send(method, params = {}, sessionId = undefined) {
    const id = this.nextId++;
    const msg = { id, method, params };
    if (sessionId) msg.sessionId = sessionId;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject, method });
      this.ws.send(JSON.stringify(msg));
    });
  }

  /** `fn(message)` for every event; returns the unsubscribe function. */
  on(fn) {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  /** A new page, attached with a flat session. */
  async newPage() {
    const { targetId } = await this.send('Target.createTarget', { url: 'about:blank' });
    const { sessionId } = await this.send('Target.attachToTarget', { targetId, flatten: true });
    return new Page(this, targetId, sessionId);
  }

  /** Cumulative CPU seconds per process: `[{ type, id, cpuTime }]`. */
  async processes() {
    const { processInfo } = await this.send('SystemInfo.getProcessInfo');
    return processInfo;
  }

  async close() {
    try {
      await Promise.race([this.send('Browser.close'), sleep(3000)]);
    } catch {
      // The process is going away either way.
    }
    this.ws?.close();
    if (this.child.exitCode === null) {
      await Promise.race([new Promise((r) => this.child.once('exit', r)), sleep(5000)]);
      if (this.child.exitCode === null) this.child.kill();
    }
    for (let i = 0; i < 20; i += 1) {
      try {
        await rm(this.profile, { recursive: true, force: true });
        return;
      } catch {
        await sleep(250); // the browser may still hold profile files for a moment
      }
    }
  }
}

export class Page {
  constructor(browser, targetId, sessionId) {
    this.browser = browser;
    this.targetId = targetId;
    this.sessionId = sessionId;
  }

  send(method, params = {}) {
    return this.browser.send(method, params, this.sessionId);
  }

  /** Evaluate `expression` in the page and return its value (awaiting promises). */
  async eval(expression) {
    const r = await this.send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true });
    if (r.exceptionDetails) throw new Error(`page: ${r.exceptionDetails.exception?.description || r.exceptionDetails.text}`);
    return r.result.value;
  }

  /** Poll `expression` until it is truthy; resolves to its value. */
  async waitFor(expression, timeoutMs = 20000, what = expression) {
    const until = Date.now() + timeoutMs;
    for (;;) {
      const v = await this.eval(expression).catch(() => undefined);
      if (v) return v;
      if (Date.now() > until) throw new Error(`timed out waiting for ${what}`);
      await sleep(50);
    }
  }

  /** Console errors and uncaught exceptions, collected from the moment this is called. */
  collectErrors() {
    const errors = [];
    this.browser.on((msg) => {
      if (msg.sessionId !== this.sessionId) return;
      if (msg.method === 'Runtime.exceptionThrown') errors.push(msg.params.exceptionDetails?.exception?.description || msg.params.exceptionDetails?.text);
      if (msg.method === 'Runtime.consoleAPICalled' && msg.params.type === 'error') errors.push(msg.params.args.map((a) => a.value ?? a.description).join(' '));
    });
    return errors;
  }

  async close() {
    await this.browser.send('Target.closeTarget', { targetId: this.targetId }).catch(() => {});
  }
}

export { sleep };
