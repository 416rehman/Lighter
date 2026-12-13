// API client for the local Lighter server. The web README documents the requests.
// Bearer auth on every request; the WebSocket carries the token as a subprotocol so it never
// appears in URLs or access logs.

const TOKEN_KEY = 'lighter.token';
export const WS_PROTOCOL = 'lighter.v1';
const BEARER_PREFIX = 'lighter.bearer.';
const PREVIEW_TIMEOUT_MS = 15000;

/** The server wants a token we do not have (or rejected the one we sent). */
export class AuthError extends Error {
  constructor() {
    super('authorization required');
    this.name = 'AuthError';
  }
}

/** A non-2xx response with the server's message when it sent one. */
export class HttpError extends Error {
  constructor(status, message) {
    super(message || `HTTP ${status}`);
    this.name = 'HttpError';
    this.status = status;
  }
}

function readToken() {
  try {
    return sessionStorage.getItem(TOKEN_KEY) || '';
  } catch {
    return '';
  }
}

/** base64url of the UTF-8 token: only RFC 7230 token characters, valid in a subprotocol. */
export function bearerProtocol(token) {
  const bytes = new TextEncoder().encode(token);
  let bin = '';
  for (const b of bytes) bin += String.fromCharCode(b);
  return BEARER_PREFIX + btoa(bin).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}

/** Filename from a Content-Disposition header (RFC 6266, `filename*` preferred). */
export function dispositionName(header) {
  if (!header) return '';
  const star = /filename\*\s*=\s*([^']*)'[^']*'([^;]+)/i.exec(header);
  if (star) {
    try {
      return decodeURIComponent(star[2].trim());
    } catch {
      /* fall through to the plain parameter */
    }
  }
  const plain = /filename\s*=\s*("((?:[^"\\]|\\.)*)"|[^;]+)/i.exec(header);
  if (!plain) return '';
  return (plain[2] !== undefined ? plain[2].replace(/\\(.)/g, '$1') : plain[1]).trim();
}

async function errorMessage(res) {
  try {
    const type = res.headers.get('content-type') || '';
    if (type.includes('json')) {
      const body = await res.json();
      return body.error || body.message || '';
    }
    return (await res.text()).slice(0, 200);
  } catch {
    return '';
  }
}

function xhrMessage(xhr) {
  try {
    const type = xhr.getResponseHeader('content-type') || '';
    if (type.includes('json')) {
      const text = typeof xhr.response === 'string' ? xhr.response : '';
      if (text) {
        const body = JSON.parse(text);
        return body.error || body.message || '';
      }
    }
  } catch {
    /* no readable body */
  }
  return '';
}

export class Api {
  constructor(base = '') {
    this.base = base;
    this.token = readToken();
  }

  get hasToken() {
    return this.token !== '';
  }

  setToken(token) {
    this.token = token.trim();
    try {
      if (this.token) sessionStorage.setItem(TOKEN_KEY, this.token);
      else sessionStorage.removeItem(TOKEN_KEY);
    } catch {
      /* storage disabled: the token lives for this page only */
    }
  }

  #headers(extra = {}) {
    return this.token ? { ...extra, Authorization: `Bearer ${this.token}` } : extra;
  }

  async fetch(path, init = {}) {
    let res;
    try {
      res = await fetch(this.base + path, { ...init, headers: this.#headers(init.headers), credentials: 'same-origin' });
    } catch {
      throw new HttpError(0, 'Server unreachable');
    }
    if (res.status === 401) throw new AuthError();
    if (!res.ok) throw new HttpError(res.status, await errorMessage(res));
    return res;
  }

  async json(path, init) {
    return (await this.fetch(path, init)).json();
  }

  schema() {
    return this.json('/api/v1/schema');
  }

  /** This build: `{ name, version, target, license, releases, notices }` (the About tab). */
  about() {
    return this.json('/api/v1/about');
  }

  /**
   * Multipart POST with upload progress (fetch has none). `parts` is a list of
   * `[name, value, filename?]`. Resolves to the XMLHttpRequest once the response is complete.
   */
  upload(path, parts, { responseType = 'json', onProgress, signal } = {}) {
    return new Promise((resolve, reject) => {
      const form = new FormData();
      for (const [name, value, filename] of parts) {
        if (filename !== undefined) form.append(name, value, filename);
        else form.append(name, value);
      }
      const xhr = new XMLHttpRequest();
      xhr.open('POST', this.base + path);
      xhr.responseType = responseType;
      if (this.token) xhr.setRequestHeader('Authorization', `Bearer ${this.token}`);
      if (onProgress) {
        xhr.upload.onprogress = (e) => onProgress(e.loaded, e.lengthComputable ? e.total : 0, false);
        xhr.upload.onload = () => onProgress(1, 1, true);
      }
      xhr.onerror = () => reject(new HttpError(0, 'Server unreachable'));
      xhr.onabort = () => reject(new DOMException('aborted', 'AbortError'));
      xhr.onload = async () => {
        if (xhr.status === 401) return reject(new AuthError());
        if (xhr.status < 200 || xhr.status >= 300) {
          let message = '';
          if (xhr.responseType === 'blob' && xhr.response) {
            try {
              const text = await xhr.response.text();
              message = JSON.parse(text).error || '';
            } catch {
              message = '';
            }
          } else {
            message = xhrMessage(xhr);
          }
          return reject(new HttpError(xhr.status, message));
        }
        resolve(xhr);
      };
      if (signal) {
        if (signal.aborted) return reject(new DOMException('aborted', 'AbortError'));
        signal.addEventListener('abort', () => xhr.abort(), { once: true });
      }
      xhr.send(form);
    });
  }

  /** POST /api/v1/compress for one file; resolves to the compressed result. */
  async compress(file, config, overrides, opts) {
    const parts = [];
    if (config && Object.keys(config).length > 0) parts.push(['config', jsonBlob(config), 'config.json']);
    if (overrides) parts.push(['overrides', jsonBlob({ 0: overrides }), 'overrides.json']);
    parts.push(['file', file, file.name]);
    const xhr = await this.upload('/api/v1/compress', parts, { ...opts, responseType: 'blob' });
    const num = (h) => {
      const v = xhr.getResponseHeader(h);
      return v === null || v === '' ? NaN : Number(v);
    };
    const blob = xhr.response;
    const original = num('X-Lighter-Original-Bytes');
    const compressed = num('X-Lighter-Compressed-Bytes');
    return {
      blob,
      name: dispositionName(xhr.getResponseHeader('Content-Disposition')) || file.name,
      original: Number.isFinite(original) ? original : file.size,
      compressed: Number.isFinite(compressed) ? compressed : blob.size,
      result: xhr.getResponseHeader('X-Lighter-Result'),
      savings: num('X-Lighter-Savings-Pct'),
      // SSIMULACRA2 of the result when the engine scored it (images); undefined otherwise.
      ssim: Number.isFinite(num('X-Lighter-Ssimulacra2')) ? num('X-Lighter-Ssimulacra2') : undefined,
    };
  }

  /** POST /api/v1/sessions with every file; resolves to `{ id }`. */
  /** `screen` is the monitor in device px, which the server sizes previews by. */
  async createSession(files, config, overrides, screen, opts) {
    const parts = [];
    if (config && Object.keys(config).length > 0) parts.push(['config', jsonBlob(config), 'config.json']);
    if (overrides && Object.keys(overrides).length > 0) parts.push(['overrides', jsonBlob(overrides), 'overrides.json']);
    if (screen) parts.push(['screen', jsonBlob({ width: screen[0], height: screen[1] }), 'screen.json']);
    for (const f of files) parts.push(['file', f, f.name]);
    const xhr = await this.upload('/api/v1/sessions', parts, { ...opts, responseType: 'text' });
    const body = JSON.parse(xhr.response || '{}');
    if (!body.id) throw new HttpError(xhr.status, 'Server returned no session id');
    return body;
  }

  /** WebSocket for a session's cells; the token rides in a subprotocol, never in the URL. */
  socket(id) {
    const scheme = location.protocol === 'https:' ? 'wss:' : 'ws:';
    const url = `${scheme}//${location.host}${this.base}/api/v1/sessions/${encodeURIComponent(id)}`;
    const ws = this.token ? new WebSocket(url, [WS_PROTOCOL, bearerProtocol(this.token)]) : new WebSocket(url);
    ws.binaryType = 'arraybuffer';
    return ws;
  }

  summary(id) {
    return this.json(`/api/v1/sessions/${encodeURIComponent(id)}`);
  }

  files(id, from, limit) {
    return this.json(`/api/v1/sessions/${encodeURIComponent(id)}/files?from=${from}&limit=${limit}`);
  }

  /** Apply changed settings to files of a running session (server re-queues them). */
  apply(id, body) {
    return this.fetch(`/api/v1/sessions/${encodeURIComponent(id)}/apply`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
    });
  }

  /** Cancel a session; servers without the route answer 404/405, which callers ignore. */
  async cancel(id) {
    try {
      await this.fetch(`/api/v1/sessions/${encodeURIComponent(id)}`, { method: 'DELETE' });
    } catch {
      /* best effort */
    }
  }

  fileUrl(id, index) {
    return `${this.base}/api/v1/sessions/${encodeURIComponent(id)}/files/${index}`;
  }

  /** A session file's bytes: the result, or with `original` the upload as the server holds it. */
  async fileBlob(id, index, { original = false, signal } = {}) {
    const path = `/api/v1/sessions/${encodeURIComponent(id)}/files/${index}${original ? '/original' : ''}`;
    return (await this.fetch(path, { signal })).blob();
  }

  /**
   * The files of a session the page removed (Delete): the server leaves them out of the
   * archive and the totals, and keeps them for undo.
   */
  setRemoved(id, files) {
    return this.fetch(`/api/v1/sessions/${encodeURIComponent(id)}/removed`, {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ files }),
    });
  }

  /**
   * Preview of one file: RGBA, waveform peaks or page aspect, or null when there is none.
   * `edge` is the long edge the slab can show; the server may answer with less.
   */
  async preview(id, index, edge) {
    let res;
    try {
      const query = edge > 0 ? `?edge=${edge}` : '';
      // Previews are queued one at a time; a stalled one must not hold up the rest.
      const signal = AbortSignal.timeout(PREVIEW_TIMEOUT_MS);
      res = await this.fetch(`/api/v1/sessions/${encodeURIComponent(id)}/files/${index}/preview${query}`, { signal });
    } catch (err) {
      if (err instanceof HttpError && (err.status === 404 || err.status === 405 || err.status === 501)) return null;
      throw err;
    }
    if (res.status === 204) return null;
    const type = (res.headers.get('content-type') || '').split(';')[0].trim();
    if (type === 'application/vnd.lighter.rgba') {
      const buf = await res.arrayBuffer();
      if (buf.byteLength < 4) return null;
      const view = new DataView(buf);
      const width = view.getUint16(0, true);
      const height = view.getUint16(2, true);
      if (buf.byteLength < 4 + width * height * 4 || width === 0 || height === 0) return null;
      return { type: 'rgba', width, height, pixels: new Uint8ClampedArray(buf, 4, width * height * 4) };
    }
    if (type === 'application/vnd.lighter.peaks') return { type: 'peaks', peaks: new Uint8Array(await res.arrayBuffer()) };
    if (type === 'application/json') {
      const body = await res.json();
      if (body.width_pt > 0 && body.height_pt > 0) return { type: 'page', aspect: body.width_pt / body.height_pt };
      return null;
    }
    if (type.startsWith('image/')) return { type: 'image', blob: await res.blob() };
    return null;
  }

  /**
   * Save a URL as a file. Without a token the browser's download manager streams it; with one,
   * the bytes come through fetch so the Authorization header can travel with them.
   */
  async download(url, name) {
    if (!this.token) {
      clickDownload(url, name);
      return;
    }
    const res = await this.fetch(url.slice(this.base.length));
    const blob = await res.blob();
    const href = URL.createObjectURL(blob);
    clickDownload(href, name || dispositionName(res.headers.get('Content-Disposition')));
    setTimeout(() => URL.revokeObjectURL(href), 60_000);
  }
}

function jsonBlob(value) {
  return new Blob([JSON.stringify(value)], { type: 'application/json' });
}

export function clickDownload(href, name) {
  const a = document.createElement('a');
  a.href = href;
  if (name !== undefined) a.download = name || '';
  a.rel = 'noopener';
  a.style.display = 'none';
  document.body.append(a);
  a.click();
  a.remove();
}
