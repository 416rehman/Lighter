// Keep files in drop order with their packed cells. The stage reads this
// model directly. Update totals as individual files change.

import { applyFrame, forEachUpdate, groupOf, stateOf, valueOf, decayOf, withDecay, pack, ACTIVE, DONE, FINAL, ERROR_VALUE, DECAY_MAX } from './cells.js';
import { bandOrder } from './layout.js';

/** Cells per GPU upload page (16 KB). */
export const PAGE_SHIFT = 12;
/**
 * Decay steps per second: a 31-step pulse lasts about half a second. The desktop steps once per
 * rendered frame; the page steps by time so 120 Hz and 60 Hz displays show the same pulse.
 */
const DECAY_RATE = 60;

/** One upload: a single-file compress or a server session, covering [offset, offset + count). */
export class Batch {
  constructor(kind, offset, count) {
    this.kind = kind; // 'single' | 'session'
    this.offset = offset;
    this.count = count;
    this.id = null; // server session id
    this.phase = 'uploading'; // uploading → running → finished | failed | cancelled
    this.sent = 0;
    this.total = 0;
    this.socket = null;
    this.remote = null; // server totals for sessions whose file sizes this page never saw
    this.archive = null;
    this.result = null; // single: { blob, name, ssim }
    this.error = '';
    this.abort = new AbortController();
    this.serverCount = count; // files the server holds for this batch, removed ones included
    this.sized = false; // the page knows every input size (its own uploads)
    // Delete takes files off the page, never off the server: page position ↔ server index
    // maps exist once a file of this batch was removed (null means the identity).
    this.map = null; // page position → server index
    this.back = null; // server index → page position, −1 while removed
    this.parked = new Map(); // server index → removed file, kept current for undo
  }

  get live() {
    return this.phase === 'uploading' || this.phase === 'running' || this.phase === 'finishing';
  }

  /** Server index of the file at page position `pos` of this batch. */
  serverIndex(pos) {
    return this.map ? this.map[pos] : pos;
  }

  /** Page position of server file `server`, or −1 while it is removed (or unknown). */
  position(server) {
    if (this.back) return server < this.back.length ? this.back[server] : -1;
    return server >= 0 && server < this.count ? server : -1;
  }
}

export class Session {
  constructor() {
    this.clear();
  }

  clear() {
    this.count = 0;
    this.capacity = 0;
    this.cells = new Uint32Array(0);
    this.sizes = new Float64Array(0);
    this.outs = new Float64Array(0);
    this.names = [];
    this.files = [];
    this.outputNames = [];
    this.messages = [];
    this.scores = []; // SSIMULACRA2 of a result, when the engine reported one
    this.batches = [];
    this.pulses = new Set();
    this.decayCarry = 0;
    this.states = new Float64Array(5); // queued, active, done, optimal, error
    this.inTotal = 0;
    this.doneIn = 0;
    this.doneOut = 0;
    this.gCount = new Float64Array(256);
    this.gIn = new Float64Array(256);
    this.gDoneIn = new Float64Array(256);
    this.gDoneOut = new Float64Array(256);
    this.gFinished = new Float64Array(256);
    this.order = new Uint32Array(0);
    this.inverse = new Uint32Array(0);
    this.groups = [];
    this.orderDirty = true;
    this.pages = new Uint8Array(0);
    this.allDirty = true;
    this.revision = 0; // any cell change
    this.structure = 0; // count or grouping change
    this.listeners = new Set();
    // Preview long edge: the monitor it was sized for, the count it was
    // computed at, and the edge, which only shrinks while the session grows.
    this.previewSizing = null;
  }

  /** `fn(kind, index)` with kind 'cell' | 'structure' | 'totals' | 'result'. */
  subscribe(fn) {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  #emit(kind, index = -1) {
    for (const fn of this.listeners) fn(kind, index);
  }

  #grow(capacity) {
    if (capacity <= this.capacity) return;
    let cap = Math.max(64, this.capacity);
    while (cap < capacity) cap *= 2;
    const grow = (Ctor, old, fill) => {
      const next = new Ctor(cap);
      if (fill !== undefined) next.fill(fill);
      next.set(old.subarray(0, this.count));
      return next;
    };
    this.cells = grow(Uint32Array, this.cells);
    this.sizes = grow(Float64Array, this.sizes, NaN);
    this.outs = grow(Float64Array, this.outs, NaN);
    this.pages = new Uint8Array((cap >> PAGE_SHIFT) + 1);
    this.allDirty = true;
    this.capacity = cap;
  }

  /**
   * Append a batch of `count` files. `entries[i]` = { name, size, file, group, hash } when the
   * page knows them (uploads); omitted for reattached sessions.
   */
  addBatch(kind, count, entries) {
    const batch = new Batch(kind, this.count, count);
    batch.sized = !!entries;
    this.#grow(this.count + count);
    for (let i = 0; i < count; i += 1) {
      const index = this.count + i;
      const e = entries?.[i];
      const group = e ? e.group : 4;
      const cell = pack({ group, hash: e ? e.hash : 0 });
      this.cells[index] = cell;
      this.names[index] = e?.name;
      this.files[index] = e?.file || null;
      this.sizes[index] = e ? e.size : NaN;
      this.outs[index] = NaN;
      this.messages[index] = '';
      this.scores[index] = undefined;
      this.outputNames[index] = undefined;
      this.gCount[group] += 1;
      this.states[0] += 1;
      if (e) {
        this.inTotal += e.size;
        this.gIn[group] += e.size;
      }
    }
    this.count += count;
    this.batches.push(batch);
    this.orderDirty = true;
    this.allDirty = true;
    this.structure += 1;
    this.revision += 1;
    this.#emit('structure');
    return batch;
  }

  batchOf(index) {
    for (const b of this.batches) if (index >= b.offset && index < b.offset + b.count) return b;
    return null;
  }

  #stateSlot(v) {
    const st = stateOf(v);
    if (st < FINAL) return st;
    return valueOf(v) === ERROR_VALUE ? 4 : 3;
  }

  /** Output bytes of a finished file: exact when known, else estimated from its savings. */
  #outOf(index, v) {
    const exact = this.outs[index];
    if (exact >= 0) return exact;
    const size = this.sizes[index];
    return stateOf(v) === DONE ? size * (1 - valueOf(v) / 100) : size;
  }

  #account(index, v, sign) {
    const g = groupOf(v);
    this.states[this.#stateSlot(v)] += sign;
    if (stateOf(v) < DONE) return;
    this.gFinished[g] += sign;
    const size = this.sizes[index];
    if (!(size >= 0)) return;
    const out = this.#outOf(index, v);
    this.doneIn += sign * size;
    this.doneOut += sign * out;
    this.gDoneIn[g] += sign * size;
    this.gDoneOut[g] += sign * out;
  }

  #change(index, prev, next, pulse = true) {
    this.#account(index, prev, -1);
    const gPrev = groupOf(prev);
    const gNext = groupOf(next);
    if (gPrev !== gNext) {
      this.gCount[gPrev] -= 1;
      this.gCount[gNext] += 1;
      const size = this.sizes[index];
      if (size >= 0) {
        this.gIn[gPrev] -= size;
        this.gIn[gNext] += size;
      }
      this.orderDirty = true;
    }
    if (!pulse) {
      // A restated cell is not news: no completion pulse, and no decay left over from the server.
      if (decayOf(next) > 0) {
        next = withDecay(next, 0);
        this.cells[index] = next;
      }
    } else if (stateOf(next) >= DONE && stateOf(prev) < DONE && decayOf(next) === 0) {
      // Completion pulse: the client starts it when the server did not.
      next = withDecay(next, DECAY_MAX);
      this.cells[index] = next;
    }
    if (decayOf(next) > 0) this.pulses.add(index);
    this.#account(index, next, 1);
    this.pages[index >> PAGE_SHIFT] = 1;
    this.revision += 1;
  }

  /** Set one cell (single-file batches and local re-runs). */
  setCell(index, value) {
    const prev = this.cells[index];
    if (prev === value) return;
    this.cells[index] = value;
    this.#change(index, prev, value);
    this.#emit('cell', index);
  }

  /**
   * Apply a binary WebSocket frame of CellUpdates to a batch. A `snapshot` (the first frame after
   * a connect) restates cells rather than reporting changes, so it starts no completion pulses:
   * reattaching to a finished million-file session must not flash every square at once.
   */
  applyFrame(batch, buffer, snapshot = false) {
    let changed = 0;
    if (!batch.map) {
      const view = this.cells.subarray(batch.offset, batch.offset + batch.count);
      applyFrame(buffer, view, (i, prev, next) => {
        changed += 1;
        this.#change(batch.offset + i, prev, next, !snapshot);
      });
    } else {
      forEachUpdate(buffer, (server, next) => {
        const p = batch.position(server);
        if (p < 0) {
          const parked = batch.parked.get(server);
          if (parked) parked.cell = withDecay(next, 0);
          return;
        }
        const index = batch.offset + p;
        const prev = this.cells[index];
        if (prev === next) return;
        this.cells[index] = next;
        changed += 1;
        this.#change(index, prev, next, !snapshot);
      });
    }
    if (changed > 0) this.#emit('cell');
    return changed;
  }

  /** Page index of server file `server` of `batch`, or −1 while it is removed. */
  indexOf(batch, server) {
    const p = batch.position(server);
    return p >= 0 ? batch.offset + p : -1;
  }

  /** `{ batch, server }` of page file `index`, or null. */
  locate(index) {
    const batch = this.batchOf(index);
    return batch ? { batch, server: batch.serverIndex(index - batch.offset) } : null;
  }

  /** Only completed results retained by this tab or a server session can be saved. */
  canDownload(index) {
    const v = this.cells[index];
    if (stateOf(v) !== DONE && !(stateOf(v) === FINAL && valueOf(v) === 0)) return false;
    const loc = this.locate(index);
    if (!loc) return false;
    const { batch, server } = loc;
    return batch.kind === 'single' ? !!batch.result?.blob : !!(batch.local?.get(server)?.blob || batch.id);
  }

  /** Set the cell of a batch's file whether it is on the page or removed (late results). */
  cellFor(batch, server, value) {
    const i = this.indexOf(batch, server);
    if (i >= 0) this.setCell(i, value);
    else if (batch.parked.has(server)) batch.parked.get(server).cell = withDecay(value, 0);
  }

  cellOf(batch, server) {
    const i = this.indexOf(batch, server);
    return i >= 0 ? this.cells[i] : (batch.parked.get(server)?.cell ?? 0);
  }

  /** Exact output of a batch's file, on the page or removed; `score` is its SSIMULACRA2. */
  resultFor(batch, server, outBytes, outputName, score) {
    const i = this.indexOf(batch, server);
    if (i >= 0) {
      if (score !== undefined) this.scores[i] = score ?? undefined;
      this.setResult(i, outBytes, outputName);
      return;
    }
    const parked = batch.parked.get(server);
    if (!parked) return;
    parked.out = outBytes;
    if (outputName) parked.outputName = outputName;
    if (score !== undefined) parked.score = score ?? undefined;
  }

  /** SSIMULACRA2 of a batch's file scored after its result arrived (the loupe's worker). */
  scoreFor(batch, server, score) {
    const i = this.indexOf(batch, server);
    if (i >= 0) this.scores[i] = score;
    else if (batch.parked.has(server)) batch.parked.get(server).score = score;
  }

  messageFor(batch, server, text) {
    const i = this.indexOf(batch, server);
    if (i >= 0) this.messages[i] = text;
    else if (batch.parked.has(server)) batch.parked.get(server).message = text;
  }

  /**
   * Take files off the page (Delete): never off the disk or the server, and reversibly.
   * Returns `{ entries, remap }` (entries for `restore`; `remap(old)` → new page index or −1
   * for state the caller keys by page index), or null when nothing was removed.
   */
  remove(indices) {
    const drop = new Uint8Array(this.count);
    let n = 0;
    for (const i of indices) {
      if (i >= 0 && i < this.count && !drop[i]) {
        drop[i] = 1;
        n += 1;
      }
    }
    if (n === 0) return null;
    const entries = [];
    const plans = new Map();
    for (const b of this.batches) {
      let hit = false;
      for (let p = 0; p < b.count && !hit; p += 1) hit = drop[b.offset + p] === 1;
      if (!hit) continue;
      const plan = [];
      for (let p = 0; p < b.count; p += 1) {
        const i = b.offset + p;
        if (!drop[i]) {
          plan.push(i);
          continue;
        }
        const entry = {
          batch: b,
          server: b.serverIndex(p),
          index: i,
          cell: withDecay(this.cells[i], 0),
          size: this.sizes[i],
          out: this.outs[i],
          name: this.names[i],
          file: this.files[i],
          outputName: this.outputNames[i],
          message: this.messages[i],
          score: this.scores[i],
          extra: null, // the caller's per-file state (previews, overrides) rides along
        };
        this.#forget(i);
        b.parked.set(entry.server, entry);
        entries.push(entry);
      }
      plans.set(b, plan);
    }
    const remap = this.#rebuild(plans);
    this.#emit('structure');
    return { entries, remap };
  }

  /**
   * Put removed files back where they were (undo of Delete). `entries` from `remove`; each gets
   * its new page `index`. Returns `{ entries, remap }` like `remove`, or null.
   */
  restore(entries) {
    const back = new Map();
    for (const e of entries) {
      if (!this.batches.includes(e.batch) || e.batch.parked.get(e.server) !== e) continue;
      if (!back.has(e.batch)) back.set(e.batch, []);
      back.get(e.batch).push(e);
    }
    if (back.size === 0) return null;
    const plans = new Map();
    const restored = [];
    for (const [b, list] of back) {
      list.sort((x, y) => x.server - y.server);
      const plan = [];
      let k = 0;
      for (let p = 0; p < b.count; p += 1) {
        const server = b.serverIndex(p);
        while (k < list.length && list[k].server < server) plan.push(list[k++]);
        plan.push(b.offset + p);
      }
      while (k < list.length) plan.push(list[k++]);
      for (const e of list) b.parked.delete(e.server);
      plans.set(b, plan);
      restored.push(...list);
    }
    const remap = this.#rebuild(plans);
    for (const e of restored) this.#admit(e.index);
    this.#emit('structure');
    return { entries: restored, remap };
  }

  /** Undo a file's share of every total (it leaves the page). */
  #forget(i) {
    const v = this.cells[i];
    const g = groupOf(v);
    this.#account(i, v, -1);
    this.gCount[g] -= 1;
    const size = this.sizes[i];
    if (size >= 0) {
      this.inTotal -= size;
      this.gIn[g] -= size;
    }
  }

  /** Count a file (back on the page) into every total. */
  #admit(i) {
    const v = this.cells[i];
    const g = groupOf(v);
    this.gCount[g] += 1;
    const size = this.sizes[i];
    if (size >= 0) {
      this.inTotal += size;
      this.gIn[g] += size;
    }
    this.#account(i, v, 1);
  }

  /**
   * Lay the files out again: batches in `plans` take their listed files (old page indices, or
   * restored entries) in server order; the rest keep theirs. Returns old index → new index.
   */
  #rebuild(plans) {
    let total = 0;
    for (const b of this.batches) total += plans.has(b) ? plans.get(b).length : b.count;
    let cap = 64;
    while (cap < total) cap *= 2;
    const cells = new Uint32Array(cap);
    const sizes = new Float64Array(cap).fill(NaN);
    const outs = new Float64Array(cap).fill(NaN);
    const moved = new Int32Array(this.count).fill(-1);
    const names = [];
    const files = [];
    const outputNames = [];
    const messages = [];
    const scores = [];
    const copy = (from, to) => {
      cells[to] = this.cells[from];
      sizes[to] = this.sizes[from];
      outs[to] = this.outs[from];
      names[to] = this.names[from];
      files[to] = this.files[from];
      outputNames[to] = this.outputNames[from];
      messages[to] = this.messages[from];
      scores[to] = this.scores[from];
      moved[from] = to;
    };
    let at = 0;
    for (const b of this.batches) {
      const plan = plans.get(b);
      if (!plan) {
        for (let p = 0; p < b.count; p += 1) copy(b.offset + p, at + p);
        b.offset = at;
        at += b.count;
        continue;
      }
      const map = new Uint32Array(plan.length);
      plan.forEach((item, k) => {
        if (typeof item === 'number') {
          map[k] = b.serverIndex(item - b.offset);
          copy(item, at + k);
          return;
        }
        map[k] = item.server;
        item.index = at + k;
        cells[at + k] = item.cell;
        sizes[at + k] = item.size;
        outs[at + k] = item.out;
        names[at + k] = item.name;
        files[at + k] = item.file;
        outputNames[at + k] = item.outputName;
        messages[at + k] = item.message;
        scores[at + k] = item.score;
      });
      b.offset = at;
      b.count = plan.length;
      if (b.parked.size === 0) {
        b.map = null;
        b.back = null;
      } else {
        b.map = map;
        b.back = new Int32Array(b.serverCount).fill(-1);
        map.forEach((server, p) => {
          b.back[server] = p;
        });
      }
      at += plan.length;
    }
    const pulses = new Set();
    for (const i of this.pulses) if (moved[i] >= 0) pulses.add(moved[i]);
    this.pulses = pulses;
    this.cells = cells;
    this.sizes = sizes;
    this.outs = outs;
    this.names = names;
    this.files = files;
    this.outputNames = outputNames;
    this.messages = messages;
    this.scores = scores;
    this.capacity = cap;
    this.count = total;
    this.pages = new Uint8Array((cap >> PAGE_SHIFT) + 1);
    this.inverse = new Uint32Array(0);
    this.allDirty = true;
    this.orderDirty = true;
    this.structure += 1;
    this.revision += 1;
    return (i) => (i >= 0 && i < moved.length ? moved[i] : -1);
  }

  /** Exact output bytes for a finished (or future) file. */
  setResult(index, outBytes, outputName) {
    if (index < 0 || index >= this.count) return;
    const v = this.cells[index];
    const finished = stateOf(v) >= DONE;
    if (finished) this.#account(index, v, -1);
    this.outs[index] = outBytes;
    if (outputName) this.outputNames[index] = outputName;
    if (finished) this.#account(index, v, 1);
    this.#emit('result', index);
  }

  /** Known input size for a file (reattached sessions learn them from the summary). */
  setSize(index, size) {
    if (this.sizes[index] >= 0 || !(size >= 0)) return;
    const v = this.cells[index];
    const finished = stateOf(v) >= DONE;
    if (finished) this.#account(index, v, -1);
    this.sizes[index] = size;
    this.inTotal += size;
    this.gIn[groupOf(v)] += size;
    if (finished) this.#account(index, v, 1);
  }

  setRemoteTotals(batch, totals) {
    batch.remote = totals;
    this.#emit('totals');
  }

  /** Advance completion pulses; returns true while any remain. */
  tick(dt) {
    if (this.pulses.size === 0) return false;
    this.decayCarry += dt * DECAY_RATE;
    const steps = Math.floor(this.decayCarry);
    if (steps === 0) return true;
    this.decayCarry -= steps;
    for (const index of this.pulses) {
      const v = this.cells[index];
      const d = Math.max(0, decayOf(v) - steps);
      this.cells[index] = withDecay(v, d);
      this.pages[index >> PAGE_SHIFT] = 1;
      if (d === 0) this.pulses.delete(index);
    }
    this.revision += 1;
    return this.pulses.size > 0;
  }

  /** Band order (cells grouped by group id), recomputed only when grouping changed. */
  ensureOrder() {
    if (!this.orderDirty) return false;
    const { order, groups } = bandOrder(this.cells, this.count, groupOf);
    this.order = order;
    this.groups = groups;
    if (this.inverse.length < this.count) this.inverse = new Uint32Array(this.capacity);
    for (let p = 0; p < this.count; p += 1) this.inverse[order[p]] = p;
    this.orderDirty = false;
    this.structure += 1;
    return true;
  }

  /** Visit dirty upload ranges [from, to) and clear them. */
  takeDirty(fn) {
    if (this.allDirty) {
      this.allDirty = false;
      this.pages.fill(0);
      if (this.count > 0) fn(0, this.count, true);
      return;
    }
    const pages = this.pages;
    const last = (this.count - 1) >> PAGE_SHIFT;
    let p = 0;
    while (p <= last) {
      if (!pages[p]) {
        p += 1;
        continue;
      }
      let q = p;
      while (q <= last && pages[q]) {
        pages[q] = 0;
        q += 1;
      }
      fn(p << PAGE_SHIFT, Math.min(this.count, q << PAGE_SHIFT), false);
      p = q;
    }
  }

  get live() {
    return this.batches.some((b) => b.live);
  }

  get activeCount() {
    return this.states[1];
  }

  get finishedCount() {
    return this.states[2] + this.states[3] + this.states[4];
  }

  get errorCount() {
    return this.states[4];
  }

  /** `{ count, inTotal, after, finished }`: after = done outputs + pending inputs. */
  totals() {
    let inTotal = this.inTotal;
    let doneIn = this.doneIn;
    let doneOut = this.doneOut;
    for (const b of this.batches) {
      if (!b.remote) continue;
      inTotal += b.remote.in || 0;
      doneIn += b.remote.in_done || 0;
      doneOut += b.remote.out_done || 0;
    }
    return { count: this.count, inTotal, after: doneOut + (inTotal - doneIn), finished: this.finishedCount };
  }

  /** Same for one group index. */
  groupTotals(g) {
    let inTotal = this.gIn[g];
    let doneIn = this.gDoneIn[g];
    let doneOut = this.gDoneOut[g];
    for (const b of this.batches) {
      const r = b.remote?.groups?.find((x) => x.index === g);
      if (!r) continue;
      inTotal += r.in || 0;
      doneIn += r.in_done || 0;
      doneOut += r.out_done || 0;
    }
    return { count: this.gCount[g], inTotal, after: doneOut + (inTotal - doneIn), finished: this.gFinished[g] };
  }

  /** Cell as the renderers see it (state 3 split into optimal / error). */
  isActive(index) {
    return stateOf(this.cells[index]) === ACTIVE;
  }
}
