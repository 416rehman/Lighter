// MICRO_MOSAIC and GROUPED bands: one instanced draw for every
// square of every band, then one 1 px hairline_1 separator per band boundary. The vertex shader
// places square `instance_index` in its band's fill order (column-major in a landscape slab,
// row-major in a portrait one) and folds the packed cells it stands for; the fragment shader adds
// the inner grid lines and error diagonal. The stage places a single hover overlay.

struct Mosaic {
  size: vec2f,       // stage size, device px
  time: f32,         // seconds
  reserved: u32,
  bands: u32,        // band count
  motion: f32,       // 0 with reduced motion: suppress the shimmer and decay
  dpr: f32,          // scale factor s
  hair: f32,         // hairline width, device px: max(1, floor(s + 0.25))
  squares: u32,      // squares over all bands; later instances are separators
  pad0: u32,
  pad1: u32,
  pad2: u32,
};

struct Band {
  geo: vec4f,        // grid origin x, y (device px), pitch (device px), band end along the long axis
  tint: vec4f,       // group tint rgb, a = opacity (1, or 0.35 when dimmed)
  grid: vec4u,       // minor count | fill order << 31, first index into `order`, count, files per square (k)
  inst: vec4u,       // first instance, squares, gutter (device px), lift | band start << 1
};

@group(0) @binding(0) var<uniform> M: Mosaic;
@group(0) @binding(1) var<storage, read> bands: array<Band>;
@group(0) @binding(2) var<storage, read> cells: array<u32>;
@group(0) @binding(3) var<storage, read> order: array<u32>;

const ROW_MAJOR: u32 = 1u;
const CANVAS: vec3f = vec3f(0.0784, 0.0784, 0.0824);      // #141415
const COMPARTMENT: vec3f = vec3f(0.0667, 0.0667, 0.0706); // #111112
const FRONTIER: vec3f = vec3f(0.9804);                     // #FAFAFA
const HAIR1: vec3f = vec3f(0.1490, 0.1490, 0.1569);       // #262628
const HAIR2: vec3f = vec3f(0.1961, 0.1961, 0.2078);       // #323235

struct VOut {
  @builtin(position) pos: vec4f,
  @location(0) @interpolate(flat) color: vec4f,   // rgb, a = 1 when the square reads as an error
  @location(1) local: vec2f,                       // device px from the square's corner
  @location(2) @interpolate(flat) extent: vec2f,   // painted area excluding inside seams
  @location(3) @interpolate(flat) seam: f32,       // queued seam opacity
};

fn find_band(ii: u32) -> u32 {
  var lo = 0u;
  var hi = M.bands - 1u;
  loop {
    if (lo >= hi) {
      break;
    }
    let mid = (lo + hi + 1u) / 2u;
    if (bands[mid].inst.x <= ii) {
      lo = mid;
    } else {
      hi = mid - 1u;
    }
  }
  return lo;
}

fn clip(p: vec2f) -> vec4f {
  return vec4f(p.x / M.size.x * 2.0 - 1.0, 1.0 - p.y / M.size.y * 2.0, 0.0, 1.0);
}

@vertex
fn vs(@builtin(vertex_index) vi: u32, @builtin(instance_index) ii: u32) -> VOut {
  let corner = vec2f(f32(vi & 1u), f32((vi >> 1u) & 1u));
  var o: VOut;
  if (ii >= M.squares) {
    // Separator at the start of band j ≥ 1: vertical in landscape, horizontal in portrait.
    let b = bands[min(ii - M.squares + 1u, M.bands - 1u)];
    let start = f32(b.inst.w >> 1u);
    var origin = vec2f(start, 0.0);
    var extent = vec2f(M.hair, M.size.y);
    if ((b.grid.x >> 31u) == ROW_MAJOR) {
      origin = vec2f(0.0, start);
      extent = vec2f(M.size.x, M.hair);
    }
    o.pos = clip(origin + corner * extent);
    o.color = vec4f(HAIR1, 0.0);
    o.local = vec2f(0.0);
    o.extent = vec2f(1e9);
    o.seam = 0.0;
    return o;
  }

  let b = bands[find_band(ii)];
  let s = ii - b.inst.x;
  let minor = max(b.grid.x & 0x7fffffffu, 1u);
  let row_major = (b.grid.x >> 31u) == ROW_MAJOR;
  // Balance the shorter lines at the end. Use identical integer rounding for
  // both sides of each shared edge, as layout.js does for pointer hit testing.
  let major = max(1u, (b.inst.y + minor - 1u) / minor);
  let per_line = max(1u, b.inst.y / major);
  let extra = b.inst.y % major;
  let split = extra * (per_line + 1u);
  let slots = per_line + u32(s < split);
  let line = select(extra + (s - min(s, split)) / per_line, s / slots, s < split);
  let slot = s - line * per_line - min(line, extra);
  let indices = select(vec2u(line, slot), vec2u(slot, line), row_major);
  let counts = select(vec2u(major, slots), vec2u(slots, major), row_major);
  let band_end = select(vec2f(b.geo.w, M.size.y), vec2f(M.size.x, b.geo.w), row_major);
  let span = vec2u(band_end - b.geo.xy);
  let first = (indices * span + counts / 2u) / counts;
  let last = ((indices + 1u) * span + counts / 2u) / counts;
  let size = vec2f(last - first);
  let p = b.geo.xy + vec2f(first) + corner * size;

  // Fold the k files this square stands for, as the desktop's reduce pass does: any active file
  // lights the square; otherwise the finished share mixes queued toward the Done surface on the
  // first file hash and mean savings; error only when most failed.
  let k = max(b.grid.w, 1u);
  let start = s * k;
  let end = min(start + k, b.grid.z);
  var n_active = 0u;
  var finished = 0u;
  var errors = 0u;
  var saved_sum = 0u;
  var saved_n = 0u;
  var hash = 0.0;
  var decay = 0u;
  for (var c = start; c < end; c = c + 1u) {
    let v = cells[order[b.grid.y + c]];
    let state = (v >> 8u) & 3u;
    let value = (v >> 11u) & 0xffu;
    if (c == start) { hash = f32((v >> 19u) & 0xffu) / 255.0; }
    decay = max(decay, (v >> 27u) & 31u);
    if (state == 1u) {
      n_active += 1u;
    } else if (state == 2u) {
      finished += 1u;
      saved_sum += min(value, 100u);
      saved_n += 1u;
    } else if (state == 3u) {
      finished += 1u;
      if (value == 255u) {
        errors += 1u;
      }
    }
  }
  let frac = f32(finished * 255u / max(end - start, 1u)) / 255.0;
  let tint = b.tint.rgb * (1.0 + 0.25 * f32(b.inst.w & 1u));
  var color = COMPARTMENT;
  var diagonal = 0.0;
  if (n_active > 0u) {
    let shimmer = select(1.0, 0.91 + 0.09 * sin(15.70796 * M.time + 6.2831853 * hash), M.motion > 0.0);
    color = FRONTIER * shimmer;
  } else if (finished > 0u && errors * 2u > finished) {
    color = mix(COMPARTMENT, HAIR1, frac);
    diagonal = 1.0;
  } else if (finished > 0u) {
    var done = tint * 0.9;
    if (saved_n > 0u) {
      let savings = f32(saved_sum / saved_n) / 100.0;
      done = 1.5 * tint * (0.62 + 0.55 * hash) * (1.0 + 0.22 * savings);
    }
    color = mix(COMPARTMENT, min(done, vec3f(1.0)), frac);
  }
  let pulse = 0.5 * M.motion * f32(decay) / 31.0;
  color = mix(CANVAS, min(color + vec3f(pulse), vec3f(1.0)), b.tint.a);

  // Only the shared right and bottom edges reserve a seam. The band perimeter stays flush.
  let gutter = select(vec2f(0.0), vec2f(f32(b.inst.z)), last < span);
  o.pos = clip(p);
  o.color = vec4f(color, diagonal);
  o.local = corner * size;
  o.extent = max(vec2f(1.0), size - gutter);
  o.seam = select(0.0, b.tint.a, n_active == 0u && finished == 0u);
  return o;
}

@fragment
fn fs(in: VOut) -> @location(0) vec4f {
  let size = in.extent;
  let l = in.local;
  if (any(l >= size)) {
    return vec4f(mix(CANVAS, HAIR1, in.seam), 1.0);
  }
  var col = in.color.rgb;
  // Error squares of 6 px and more carry a 1 px hairline_2 diagonal.
  if (in.color.a > 0.0 && min(size.x, size.y) >= 6.0 * M.dpr) {
    let d = abs(l.x * size.y + l.y * size.x - size.x * size.y) / length(size);
    col = mix(col, HAIR2, clamp(0.5 + 0.5 * M.hair - d, 0.0, 1.0));
  }
  return vec4f(col, 1.0);
}
