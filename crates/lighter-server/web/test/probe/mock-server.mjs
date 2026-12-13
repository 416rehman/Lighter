// A stand-in for `lighter serve` that the probe steers: it serves the real web mirror from
// web/ (and the fonts from assets/fonts) and answers the API routes the page uses (README.md,
// "API the page uses") from a scripted session instead of an engine, so a measurement can hold a
// file at 1 % or finish 2,000 files per frame for as long as it needs.

import http from 'node:http';
import { createHash } from 'node:crypto';
import { readFile } from 'node:fs/promises';
import path from 'node:path';

import { pack, DONE, FINAL } from '../../js/cells.js';

const TYPES = {
  '.html': 'text/html; charset=utf-8',
  '.js': 'text/javascript; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.wgsl': 'text/wgsl; charset=utf-8',
  '.svg': 'image/svg+xml',
  '.woff2': 'font/woff2',
};
const WS_GUID = '258EAFA5-E914-47DA-95CA-C5AB0DC85B11';
const TICK_MS = 4;
const TOTALS_MS = 250;
const FINISH_CHUNK = 65536;

const GROUPS = [
  { index: 0, key: 'images', name: 'Images', tint: [0.16, 0.17, 0.19], ext: ['jpg', 'jpeg', 'png', 'webp'] },
  { index: 1, key: 'docs', name: 'Docs', tint: [0.19, 0.17, 0.15], ext: ['pdf'] },
  { index: 2, key: 'video', name: 'Video', tint: [0.15, 0.16, 0.16], ext: ['mp4'] },
  { index: 3, key: 'audio', name: 'Audio', tint: [0.17, 0.17, 0.16], ext: ['mp3'] },
  { index: 4, key: 'misc', name: 'Misc', tint: [0.14, 0.14, 0.15], ext: ['zip'] },
];

/** The JSON Schema the real server generates, reduced to one parameter per scope. */
function schemaDoc() {
  const properties = {
    all: { 'x-lighter-scope': 'all', properties: { intensity: { type: 'integer', minimum: 1, maximum: 5, default: 3, title: 'INTENSITY' } } },
  };
  for (const g of GROUPS) {
    properties[g.key] = {
      'x-lighter-scope': 'group',
      'x-lighter-index': g.index,
      title: g.name,
      'x-lighter-tint': g.tint,
      'x-lighter-extensions': g.ext,
      properties: {},
    };
    properties[g.ext[0]] = {
      'x-lighter-scope': 'codec',
      'x-lighter-group': g.key,
      'x-lighter-extensions': g.ext,
      title: g.ext[0].toUpperCase(),
      properties: { strip: { type: 'boolean', default: true, title: 'STRIP METADATA' } },
    };
  }
  return { properties };
}

function mix32(x) {
  let h = Math.imul(x ^ (x >>> 16), 0x7feb352d);
  h = Math.imul(h ^ (h >>> 15), 0x846ca68b);
  return (h ^ (h >>> 16)) >>> 0;
}

/**
 * A photograph-like RGBA preview (sky, sun, two ridges, textured ground, a dark subject), the
 * same for the same file and edge; `application/vnd.lighter.rgba` framing.
 */
export function photo(index, edge) {
  const w = edge;
  const h = Math.max(1, Math.round((edge * 3) / 4));
  const out = Buffer.alloc(4 + w * h * 4);
  out.writeUInt16LE(w, 0);
  out.writeUInt16LE(h, 2);
  const r = (k) => mix32(index * 7919 + k) / 4294967296;
  const sunX = 0.2 + 0.6 * r(1);
  const sunY = 0.15 + 0.2 * r(2);
  const f1 = 1 + 3 * r(3);
  const f2 = 4 + 6 * r(4);
  const p1 = 6.283 * r(5);
  const p2 = 6.283 * r(6);
  const subjectX = 0.3 + 0.4 * r(7);
  for (let y = 0; y < h; y += 1) {
    const v = y / h;
    for (let x = 0; x < w; x += 1) {
      const u = x / w;
      const ridge1 = 0.5 + 0.07 * Math.sin(u * 6.283 * f1 + p1) + 0.03 * Math.sin(u * 6.283 * f2 + p2);
      const ridge2 = 0.62 + 0.05 * Math.sin(u * 6.283 * f2 * 0.7 + p1 * 2);
      let l;
      if (v < ridge1) {
        const dx = u - sunX;
        const dy = (v - sunY) * 0.75;
        const d2 = dx * dx + dy * dy;
        l = 0.78 - 0.4 * v + 0.35 * Math.exp(-d2 / 0.004) + 0.1 * Math.exp(-d2 / 0.05);
      } else if (v < ridge2) {
        l = 0.32 + 0.08 * Math.sin(u * 40 + v * 13);
      } else {
        const grain = (mix32((y * 65599) ^ (x * 2654435761)) & 255) / 255;
        l = 0.42 - 0.25 * (v - ridge2) + 0.08 * Math.sin(u * 90 + Math.sin(v * 30) * 3) + 0.06 * grain;
      }
      const sx = (u - subjectX) / 0.06;
      const sy = (v - 0.55) / 0.3;
      if (sx * sx + sy * sy < 1 && v > 0.3) l *= 0.25;
      const o = 4 + (y * w + x) * 4;
      const c = Math.max(0, Math.min(1, l)) * 255;
      out[o] = Math.min(255, c * 1.06);
      out[o + 1] = c;
      out[o + 2] = c * 0.92;
      out[o + 3] = 255;
    }
  }
  return out;
}

/**
 * A session whose cells a script moves. `initial(i)` gives `{ state, value }` per file;
 * `advance(session, ms)` (optional) moves cells through `set` as time passes; `finish()` ends
 * every unfinished file at once.
 */
export class ScriptedSession {
  constructor({ id, count, group = 0, ext = 'jpg', size = 2_400_000, initial, advance = null }) {
    this.id = id;
    this.count = count;
    this.group = group;
    this.names = (i) => `file-${String(i).padStart(7, '0')}.${ext}`;
    this.size = (i) => size + (i % 1000) * 1000;
    this.cells = new Uint32Array(count);
    this.hashes = new Uint8Array(count);
    for (let i = 0; i < count; i += 1) {
      this.hashes[i] = mix32(i + 1) & 255;
      const { state = 0, value = 0 } = initial ? initial(i) : {};
      this.cells[i] = pack({ group, state, value, hash: this.hashes[i] });
    }
    this.advanceFn = advance;
    this.running = false; // the script's clock starts when the driver says so
    this.started = 0;
    this.changes = [];
    this.ended = false;
    this.results = [];
  }

  /** Start the script's clock (the page is connected and measured from now on). */
  start() {
    this.running = true;
  }

  /** Set file `i` to `state`/`value`; queued for the sockets. */
  set(i, state, value) {
    const next = pack({ group: this.group, state, value, hash: this.hashes[i] });
    if (this.cells[i] === next) return;
    this.cells[i] = next;
    this.changes.push(i, next);
    if (state >= DONE && this.count <= 100) this.results.push([i, Math.round(this.size(i) * (1 - value / 100)), this.names(i).replace(/\.\w+$/, '.webp'), null]);
  }

  advance(now) {
    if (!this.running || this.ended || !this.advanceFn) return;
    if (!this.started) this.started = now;
    this.advanceFn(this, now - this.started);
  }

  finish() {
    for (let i = 0; i < this.count; i += 1) {
      const st = (this.cells[i] >>> 8) & 3;
      if (st < DONE) this.set(i, DONE, 40 + (this.hashes[i] % 40));
    }
    this.ended = true;
  }

  get settled() {
    for (let i = 0; i < this.count; i += 1) if (((this.cells[i] >>> 8) & 3) < DONE) return false;
    return true;
  }

  totals() {
    let inAll = 0;
    let inDone = 0;
    let outDone = 0;
    let done = 0;
    let errors = 0;
    for (let i = 0; i < this.count; i += 1) {
      const v = this.cells[i];
      const size = this.size(i);
      inAll += size;
      const st = (v >>> 8) & 3;
      if (st >= DONE) {
        done += 1;
        inDone += size;
        const value = (v >>> 11) & 255;
        if (st === FINAL && value === 255) errors += 1;
        outDone += st === DONE ? Math.round(size * (1 - value / 100)) : size;
      }
    }
    return { in: inAll, in_done: inDone, out_done: outDone, done, errors };
  }

  file(i) {
    const v = this.cells[i];
    const st = (v >>> 8) & 3;
    const value = (v >>> 11) & 255;
    const size = this.size(i);
    return {
      index: i,
      name: this.names(i),
      group: this.group,
      in: size,
      out: st === DONE ? Math.round(size * (1 - value / 100)) : st === FINAL ? size : null,
      output: st >= DONE ? this.names(i).replace(/\.\w+$/, '.webp') : null,
      state: st,
      error: null,
      ssim: null,
    };
  }

  summary() {
    const t = this.totals();
    const g = GROUPS[this.group];
    const s = {
      id: this.id,
      count: this.count,
      settled: t.done === this.count,
      done: t.done,
      errors: t.errors,
      in: t.in,
      in_done: t.in_done,
      out: t.out_done,
      groups: [{ index: g.index, id: g.key, name: g.name, count: this.count, in: t.in, in_done: t.in_done, out_done: t.out_done }],
    };
    if (this.count <= 100) s.files = Array.from({ length: this.count }, (_, i) => this.file(i));
    return s;
  }
}

/** The server sends unmasked WebSocket frames as specified in RFC 6455. */
function wsFrame(opcode, payload) {
  const len = payload.length;
  let header;
  if (len < 126) {
    header = Buffer.alloc(2);
    header[1] = len;
  } else if (len < 65536) {
    header = Buffer.alloc(4);
    header[1] = 126;
    header.writeUInt16BE(len, 2);
  } else {
    header = Buffer.alloc(10);
    header[1] = 127;
    header.writeBigUInt64BE(BigInt(len), 2);
  }
  header[0] = 0x80 | opcode;
  return Buffer.concat([header, payload]);
}

class Socket {
  constructor(raw, session) {
    this.raw = raw;
    this.session = session;
    this.open = true;
    this.lastTotals = 0;
    this.endSent = false;
    this.pending = Buffer.alloc(0);
    raw.on('data', (d) => this.#read(d));
    raw.on('close', () => {
      this.open = false;
    });
    raw.on('error', () => {
      this.open = false;
    });
  }

  /** Client frames are masked; only close and ping matter to this server. */
  #read(data) {
    this.pending = Buffer.concat([this.pending, data]);
    while (this.pending.length >= 2) {
      const opcode = this.pending[0] & 0x0f;
      let len = this.pending[1] & 0x7f;
      let at = 2;
      if (len === 126) {
        if (this.pending.length < 4) return;
        len = this.pending.readUInt16BE(2);
        at = 4;
      } else if (len === 127) {
        if (this.pending.length < 10) return;
        len = Number(this.pending.readBigUInt64BE(2));
        at = 10;
      }
      const masked = (this.pending[1] & 0x80) !== 0;
      const total = at + (masked ? 4 : 0) + len;
      if (this.pending.length < total) return;
      const mask = masked ? this.pending.subarray(at, at + 4) : null;
      const payload = Buffer.from(this.pending.subarray(at + (masked ? 4 : 0), total));
      if (mask) for (let i = 0; i < payload.length; i += 1) payload[i] ^= mask[i & 3];
      this.pending = this.pending.subarray(total);
      if (opcode === 8) {
        this.send(8, payload.subarray(0, 2));
        this.raw.end();
        this.open = false;
        return;
      }
      if (opcode === 9) this.send(10, payload);
    }
  }

  send(opcode, payload) {
    if (this.open) this.raw.write(wsFrame(opcode, payload));
  }

  text(obj) {
    this.send(1, Buffer.from(JSON.stringify(obj)));
  }

  /** Packed CellUpdates `[index, packed, index, packed, …]`. */
  updates(list, from = 0, to = list.length) {
    const n = (to - from) >> 1;
    const buf = Buffer.alloc(n * 8);
    for (let k = 0; k < n; k += 1) {
      buf.writeUInt32LE(list[from + 2 * k], 8 * k);
      buf.writeUInt32LE(list[from + 2 * k + 1], 8 * k + 4);
    }
    this.send(2, buf);
  }

  snapshot() {
    const s = this.session;
    const g = GROUPS[s.group];
    this.text({ v: 1, id: s.id, count: s.count, groups: [{ index: g.index, key: g.key, name: g.name, count: s.count }] });
    const buf = Buffer.alloc(s.count * 8);
    for (let i = 0; i < s.count; i += 1) {
      buf.writeUInt32LE(i, 8 * i);
      buf.writeUInt32LE(s.cells[i], 8 * i + 4);
    }
    this.send(2, buf);
  }
}

/**
 * Start the server on 127.0.0.1 (a free port). `webRoot` is web/, `fontsDir` the repository's
 * assets/fonts. Returns `{ url, session, stats, close() }`; assign `server.session` to a
 * `ScriptedSession` (or null) before the page asks for it.
 */
export async function startMockServer({ webRoot, fontsDir, handleApi }) {
  const files = new Map();
  const stats = { previews: 0, summaries: 0, sockets: 0 };
  const state = { session: null };
  const sockets = new Set();
  const photos = new Map();

  const staticFile = async (url) => {
    let rel = decodeURIComponent(url.pathname);
    if (rel === '/') rel = '/index.html';
    let file;
    if (rel.startsWith('/assets/')) file = path.join(fontsDir, path.basename(rel));
    else if (!rel.startsWith('/test/') && rel !== '/README.md') file = path.join(webRoot, rel);
    if (!file || !path.resolve(file).startsWith(path.resolve(rel.startsWith('/assets/') ? fontsDir : webRoot))) return null;
    const type = TYPES[path.extname(file)];
    if (!type) return null;
    if (!files.has(file)) files.set(file, await readFile(file).catch(() => null));
    const body = files.get(file);
    return body ? { body, type } : null;
  };

  const json = (res, status, obj) => {
    const body = Buffer.from(JSON.stringify(obj));
    res.writeHead(status, { 'Content-Type': 'application/json', 'Content-Length': body.length, 'Cache-Control': 'no-store' });
    res.end(body);
  };

  const server = http.createServer(async (req, res) => {
    const url = new URL(req.url, 'http://127.0.0.1');
    const p = url.pathname;
    const s = state.session;
    try {
      if (handleApi && p.startsWith('/api/') && await handleApi(req, res, p, json)) return;
      if (p === '/api/v1/schema') return json(res, 200, schemaDoc());
      if (p === '/api/v1/about') {
        return json(res, 200, { name: 'Lighter', version: '1.0.0', target: 'probe', license: 'MIT OR Apache-2.0', releases: 'https://example.invalid/releases', notices: null });
      }
      const m = p.match(/^\/api\/v1\/sessions\/([^/]+)(\/.*)?$/);
      if (m) {
        if (!s || decodeURIComponent(m[1]) !== s.id) return json(res, 404, { error: 'no such session' });
        const rest = m[2] || '';
        if (rest === '' && req.method === 'GET') {
          stats.summaries += 1;
          return json(res, 200, s.summary());
        }
        if (rest === '/files') {
          const from = Math.max(0, parseInt(url.searchParams.get('from') || '0', 10));
          const limit = Math.min(64, Math.max(1, parseInt(url.searchParams.get('limit') || '64', 10)));
          const list = [];
          for (let i = from; i < Math.min(s.count, from + limit); i += 1) list.push(s.file(i));
          return json(res, 200, { files: list });
        }
        const pm = rest.match(/^\/files\/(\d+)\/preview$/);
        if (pm) {
          const index = Number(pm[1]);
          const edge = Math.min(2048, Math.max(32, parseInt(url.searchParams.get('edge') || '256', 10)));
          const key = `${index}|${edge}`;
          if (!photos.has(key)) photos.set(key, photo(index, edge));
          const body = photos.get(key);
          stats.previews += 1;
          res.writeHead(200, { 'Content-Type': 'application/vnd.lighter.rgba', 'Content-Length': body.length, 'Cache-Control': 'no-store' });
          return res.end(body);
        }
        if (rest === '/removed' && req.method === 'PUT') {
          res.writeHead(204);
          return res.end();
        }
        return json(res, 404, { error: 'not found' });
      }
      if (p.startsWith('/api/')) return json(res, 404, { error: 'not found' });
      const f = await staticFile(url);
      if (!f) {
        res.writeHead(404, { 'Content-Type': 'text/plain' });
        return res.end('not found');
      }
      res.writeHead(200, { 'Content-Type': f.type, 'Content-Length': f.body.length, 'Cache-Control': 'no-cache' });
      res.end(f.body);
    } catch (err) {
      res.writeHead(500, { 'Content-Type': 'text/plain' });
      res.end(String(err));
    }
  });

  server.on('upgrade', (req, raw) => {
    const url = new URL(req.url, 'http://127.0.0.1');
    const m = url.pathname.match(/^\/api\/v1\/sessions\/([^/]+)$/);
    const s = state.session;
    const key = req.headers['sec-websocket-key'];
    if (!m || !s || decodeURIComponent(m[1]) !== s.id || !key) {
      raw.end('HTTP/1.1 404 Not Found\r\n\r\n');
      return;
    }
    const accept = createHash('sha1').update(key + WS_GUID).digest('base64');
    raw.write(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`);
    raw.setNoDelay(true);
    const sock = new Socket(raw, s);
    stats.sockets += 1;
    sockets.add(sock);
    sock.snapshot();
  });

  const tick = setInterval(() => {
    const s = state.session;
    if (!s) return;
    const now = performance.now();
    s.advance(now);
    const changes = s.changes;
    s.changes = [];
    const results = s.results;
    s.results = [];
    for (const sock of sockets) {
      if (!sock.open || sock.session !== s) {
        if (!sock.open) sockets.delete(sock);
        continue;
      }
      for (let at = 0; at < changes.length; at += 2 * FINISH_CHUNK) sock.updates(changes, at, Math.min(changes.length, at + 2 * FINISH_CHUNK));
      if (results.length > 0) sock.text({ type: 'results', items: results });
      if (s.count > 100 && now - sock.lastTotals >= TOTALS_MS) {
        sock.lastTotals = now;
        const t = s.totals();
        sock.text({ type: 'totals', in: t.in, in_done: t.in_done, out_done: t.out_done, groups: [{ index: s.group, in: t.in, in_done: t.in_done, out_done: t.out_done }] });
      }
      if (s.ended && !sock.endSent && s.settled) {
        sock.endSent = true;
        sock.text({ type: 'end' });
      }
    }
  }, TICK_MS);

  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const { port } = server.address();
  return {
    url: `http://127.0.0.1:${port}/`,
    stats,
    get session() {
      return state.session;
    },
    set session(s) {
      state.session = s;
      for (const sock of sockets) sock.raw.destroy();
      sockets.clear();
    },
    close() {
      clearInterval(tick);
      for (const sock of sockets) sock.raw.destroy();
      return new Promise((resolve) => server.close(resolve));
    },
  };
}
