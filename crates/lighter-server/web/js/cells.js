// Packed u32 cell layout and the 8-byte CellUpdate wire frame.
//
//   bits 0..7   group_id
//   bits 8..9   state: 0 Queued, 1 Active, 2 Done, 3 Error/Optimal
//   bit  10     has_override_pip
//   bits 11..18 progress (Active) or savings % (Done); state 3: 0 = Optimal, 255 = Error
//   bits 19..26 visual_luma_hash
//   bits 27..31 decay_frames
//
// A CellUpdate is { index: u32, packed: u32 }, little-endian, 8 bytes; a WebSocket binary
// message carries any number of them back to back.

export const QUEUED = 0;
export const ACTIVE = 1;
export const DONE = 2;
export const FINAL = 3;

export const ERROR_VALUE = 255;
export const DECAY_MAX = 31;

export const groupOf = (v) => v & 0xff;
export const stateOf = (v) => (v >>> 8) & 3;
export const pipOf = (v) => (v >>> 10) & 1;
export const valueOf = (v) => (v >>> 11) & 0xff;
export const hashOf = (v) => (v >>> 19) & 0xff;
export const decayOf = (v) => (v >>> 27) & 31;

export const isError = (v) => stateOf(v) === FINAL && valueOf(v) === ERROR_VALUE;
export const isOptimal = (v) => stateOf(v) === FINAL && valueOf(v) !== ERROR_VALUE;
/** Finished one way or another: Done, Optimal or Error. */
export const isFinished = (v) => stateOf(v) >= DONE;

/** Pack fields into a cell; out-of-range values are masked, not clamped. */
export function pack({ group = 0, state = QUEUED, pip = 0, value = 0, hash = 0, decay = 0 }) {
  return (
    ((group & 0xff) |
      ((state & 3) << 8) |
      ((pip ? 1 : 0) << 10) |
      ((value & 0xff) << 11) |
      ((hash & 0xff) << 19) |
      ((decay & 31) << 27)) >>>
    0
  );
}

export function unpack(v) {
  return {
    group: groupOf(v),
    state: stateOf(v),
    pip: pipOf(v),
    value: valueOf(v),
    hash: hashOf(v),
    decay: decayOf(v),
  };
}

export const withDecay = (v, decay) => ((v & 0x07ffffff) | ((decay & 31) << 27)) >>> 0;
export const withPip = (v, pip) => ((v & ~(1 << 10)) | ((pip ? 1 : 0) << 10)) >>> 0;
export const withGroup = (v, group) => ((v & ~0xff) | (group & 0xff)) >>> 0;

/** Deterministic 8-bit tile variation from a file name (FNV-1a), for cells we pack ourselves. */
export function nameHash(name) {
  let h = 0x811c9dc5;
  for (let i = 0; i < name.length; i += 1) {
    h ^= name.charCodeAt(i);
    h = Math.imul(h, 0x01000193);
  }
  return ((h >>> 24) ^ (h >>> 16) ^ (h >>> 8) ^ h) & 0xff;
}

const LITTLE_ENDIAN = new Uint8Array(new Uint32Array([1]).buffer)[0] === 1;

/**
 * Apply one binary frame of CellUpdates to `cells`.
 *
 * `onChange(index, previous, next)` runs for every update whose value differs. Indices beyond
 * `limit` (default `cells.length`) are ignored because they belong to no file we know. Returns
 * the number of updates applied, or throws if the frame is not a whole number of updates.
 */
export function applyFrame(buffer, cells, onChange, limit = cells.length) {
  const bytes = buffer instanceof ArrayBuffer ? buffer : buffer.buffer;
  const offset = buffer instanceof ArrayBuffer ? 0 : buffer.byteOffset;
  const length = buffer.byteLength;
  if (length % 8 !== 0) throw new RangeError(`cell frame of ${length} bytes is not a multiple of 8`);
  const n = length / 8;
  let applied = 0;
  if (LITTLE_ENDIAN && offset % 4 === 0) {
    const words = new Uint32Array(bytes, offset, n * 2);
    for (let i = 0; i < n; i += 1) {
      const index = words[i * 2];
      if (index >= limit) continue;
      const next = words[i * 2 + 1];
      const previous = cells[index];
      if (previous !== next) {
        cells[index] = next;
        if (onChange) onChange(index, previous, next);
      }
      applied += 1;
    }
    return applied;
  }
  const view = new DataView(bytes, offset, length);
  for (let i = 0; i < n; i += 1) {
    const index = view.getUint32(i * 8, true);
    if (index >= limit) continue;
    const next = view.getUint32(i * 8 + 4, true);
    const previous = cells[index];
    if (previous !== next) {
      cells[index] = next;
      if (onChange) onChange(index, previous, next);
    }
    applied += 1;
  }
  return applied;
}

/** Visit every `(index, packed)` update of a frame in order; throws on a torn frame. */
export function forEachUpdate(buffer, fn) {
  const bytes = buffer instanceof ArrayBuffer ? buffer : buffer.buffer;
  const offset = buffer instanceof ArrayBuffer ? 0 : buffer.byteOffset;
  const length = buffer.byteLength;
  if (length % 8 !== 0) throw new RangeError(`cell frame of ${length} bytes is not a multiple of 8`);
  const view = new DataView(bytes, offset, length);
  for (let i = 0; i < length; i += 8) fn(view.getUint32(i, true), view.getUint32(i + 4, true));
}

/** Encode updates as a wire frame (used by tests and the local single-file path). */
export function encodeFrame(updates) {
  const view = new DataView(new ArrayBuffer(updates.length * 8));
  updates.forEach(([index, packed], i) => {
    view.setUint32(i * 8, index, true);
    view.setUint32(i * 8 + 4, packed >>> 0, true);
  });
  return view.buffer;
}
