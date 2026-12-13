// Shared constants and the packed per-frame records both renderers consume.

export const PALETTE = Object.freeze({
  canvas: '#141415',
  compartment: '#111112',
  hair1: '#262628',
  hair2: '#323235',
  hair3: '#3E3E42',
  ink: '#F4F4F5',
  muted: '#71717A',
  savings: '#6B9B7B',
  frontier: '#FAFAFA',
  matte: '#1C1C1E',
});

export const CLEAR_RGB = [0x14 / 255, 0x14 / 255, 0x15 / 255];

export const KIND_VISUAL = 0;
export const KIND_DOC = 1;
export const KIND_AUDIO = 2;
export const KIND_MISC = 3;

/** Tile states as the shaders see them (cell state 3 splits into optimal and error). */
export const T_QUEUED = 0;
export const T_ACTIVE = 1;
export const T_DONE = 2;
export const T_OPTIMAL = 3;
export const T_ERROR = 4;

/** Activity is an overlay on individual tiles, never a scan of the mosaic's files. */
export function showActivity(motion, state, w, h) {
  return !!motion && state === T_ACTIVE && w >= 32 && h >= 32;
}

export const NONE = 0xffffffff;

/** Tile record: 7 × vec4 (see shaders/tiles.wgsl `Tile`). */
export const TILE_FLOATS = 28;
export const TILE_BYTES = TILE_FLOATS * 4;
/** Band record: 4 × vec4 (see shaders/mosaic.wgsl `Band`). */
export const BAND_WORDS = 16;
export const BAND_BYTES = BAND_WORDS * 4;

/** Group index → surface kind. */
export function kindForGroup(groupIndex) {
  switch (groupIndex) {
    case 0:
    case 2:
      return KIND_VISUAL;
    case 1:
      return KIND_DOC;
    case 3:
      return KIND_AUDIO;
    default:
      return KIND_MISC;
  }
}

/** Growable array of packed tile records shared by the scene builder and the renderers. */
export class TileRecords {
  constructor(capacity = 128) {
    this.#alloc(capacity);
    this.count = 0;
  }

  #alloc(capacity) {
    const buffer = new ArrayBuffer(capacity * TILE_BYTES);
    const f = new Float32Array(buffer);
    const u = new Uint32Array(buffer);
    if (this.f) f.set(this.f);
    this.buffer = buffer;
    this.f = f;
    this.u = u;
    this.capacity = capacity;
  }

  reset() {
    this.count = 0;
  }

  /** Append one tile; `t` carries the fields named in tiles.wgsl. */
  push(t) {
    if (this.count >= this.capacity) this.#alloc(this.capacity * 2);
    const o = this.count * TILE_FLOATS;
    const f = this.f;
    const u = this.u;
    f[o] = t.x;
    f[o + 1] = t.y;
    f[o + 2] = t.w;
    f[o + 3] = t.h;
    f[o + 4] = t.crop[0];
    f[o + 5] = t.crop[1];
    f[o + 6] = t.crop[2];
    f[o + 7] = t.crop[3];
    f[o + 8] = t.tint[0];
    f[o + 9] = t.tint[1];
    f[o + 10] = t.tint[2];
    f[o + 11] = t.opacity;
    f[o + 12] = t.front;
    f[o + 13] = t.appear;
    f[o + 14] = t.pulse;
    f[o + 15] = t.develop; // halftone pitch in logical px, 0 when not developing
    f[o + 16] = t.veil;
    f[o + 17] = t.seed;
    f[o + 18] = t.aspect;
    f[o + 19] = t.frame;
    f[o + 20] = t.pip;
    f[o + 21] = t.focus;
    f[o + 22] = t.seams;
    f[o + 23] = t.label || 0; // the tile's own label height: the waveform keeps clear of it
    u[o + 24] = t.kind;
    u[o + 25] = t.state;
    u[o + 26] = t.layer;
    u[o + 27] = t.peaks;
    this.count += 1;
  }
}

/** Growable array of packed band records for the mosaic. */
export class BandRecords {
  constructor(capacity = 8) {
    this.#alloc(capacity);
    this.count = 0;
    this.squares = 0;
  }

  #alloc(capacity) {
    const buffer = new ArrayBuffer(capacity * BAND_BYTES);
    this.buffer = buffer;
    this.f = new Float32Array(buffer);
    this.u = new Uint32Array(buffer);
    this.capacity = capacity;
  }

  reset() {
    this.count = 0;
    this.squares = 0;
  }

  /**
   * Append a band. `x`, `y` are the device-px grid origin, `grid` comes from layout.mosaicGrid,
   * `start` and `end` bound the band along the slab's long axis (device px), `first` is the
   * band's offset into the order buffer and `count` its number of files.
   */
  push({ x, y, grid, start, end, first, count, tint, opacity, lift }) {
    if (this.count >= this.capacity) {
      const old = this.u;
      this.#alloc(this.capacity * 2);
      this.u.set(old);
    }
    const o = this.count * BAND_WORDS;
    const f = this.f;
    const u = this.u;
    f[o] = x;
    f[o + 1] = y;
    f[o + 2] = grid.pitch;
    f[o + 3] = end;
    f[o + 4] = tint[0];
    f[o + 5] = tint[1];
    f[o + 6] = tint[2];
    f[o + 7] = opacity;
    u[o + 8] = (grid.minor | (grid.order << 31)) >>> 0;
    u[o + 9] = first;
    u[o + 10] = count;
    u[o + 11] = grid.k;
    u[o + 12] = this.squares;
    u[o + 13] = grid.squares;
    u[o + 14] = grid.gutter;
    u[o + 15] = ((lift ? 1 : 0) | (start << 1)) >>> 0;
    this.squares += grid.squares;
    this.count += 1;
  }
}
