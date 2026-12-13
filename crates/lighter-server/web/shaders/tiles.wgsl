// Draw one quad per tile in a single call for up to 100 files.
// Image/video tiles show the codec preview as veiled monochrome and develop from a drifting
// halftone; docs, audio and misc tiles draw their hairline surfaces procedurally.

struct Frame {
  size: vec2f,   // stage size, logical px
  dpr: f32,
  time: f32,     // seconds
  motion: f32,   // 0 with reduced motion: no drift
  hair: f32,     // hairline width, device px: max(1, floor(s + 0.25))
  levels: f32,   // preview atlas mip levels (e, ½, ¼)
  pad0: f32,
  hover: vec4f,  // hovered tile x, y, w, h (logical px); w = 0 when none
};

struct Tile {
  rect: vec4f,   // x, y, w, h (logical px)
  crop: vec4f,   // preview uv origin and extent inside the atlas layer
  tint: vec4f,   // group tint rgb, a = opacity (1, or 0.35 when dimmed)
  anim: vec4f,   // front 0..1, appear 0..1, pulse 0..1, develop halftone pitch (logical px, 0 = none)
  look: vec4f,   // veil multiplier, seed 0..1, page aspect w/h, selection frame 0..1
  mark: vec4f,   // pip 0..1, focus 0..1, seams (1 right, 2 bottom), own label's height (logical px)
  info: vec4u,   // kind, state, preview layer, peaks offset (words)
};

@group(0) @binding(0) var<uniform> U: Frame;
@group(0) @binding(1) var<storage, read> tiles: array<Tile>;
@group(0) @binding(2) var previews: texture_2d_array<f32>;
@group(0) @binding(3) var samp: sampler;
@group(0) @binding(4) var<storage, read> peaks: array<u32>;

const NONE: u32 = 0xffffffffu;

const KIND_VISUAL: u32 = 0u;
const KIND_DOC: u32 = 1u;
const KIND_AUDIO: u32 = 2u;

const QUEUED: u32 = 0u;
const ACTIVE: u32 = 1u;
const ERROR: u32 = 4u;

const CANVAS: vec3f = vec3f(0.0784, 0.0784, 0.0824);      // #141415
const COMPARTMENT: vec3f = vec3f(0.0667, 0.0667, 0.0706); // #111112
const HAIR1: vec3f = vec3f(0.1490, 0.1490, 0.1569);       // #262628
const HAIR2: vec3f = vec3f(0.1961, 0.1961, 0.2078);       // #323235
const HAIR3: vec3f = vec3f(0.2431, 0.2431, 0.2588);       // #3E3E42
const MUTED: vec3f = vec3f(0.4431, 0.4431, 0.4784);       // #71717A
const INK: vec3f = vec3f(0.9569, 0.9569, 0.9608);         // #F4F4F5
const FRONTIER: vec3f = vec3f(0.9804, 0.9804, 0.9804);    // #FAFAFA
const MATTE: vec3f = vec3f(0.1098, 0.1098, 0.1176);       // #1C1C1E

struct VOut {
  @builtin(position) pos: vec4f,
  @location(0) @interpolate(flat) id: u32,
};

@vertex
fn vs(@builtin(vertex_index) vi: u32, @builtin(instance_index) ii: u32) -> VOut {
  let t = tiles[ii];
  let corner = vec2f(f32(vi & 1u), f32((vi >> 1u) & 1u));
  let p = t.rect.xy + corner * t.rect.zw;
  var o: VOut;
  o.pos = vec4f(p.x / U.size.x * 2.0 - 1.0, 1.0 - p.y / U.size.y * 2.0, 0.0, 1.0);
  o.id = ii;
  return o;
}

fn hash1(x: f32) -> f32 {
  return fract(sin(x * 91.3458) * 47453.5453);
}

// Hash integer lattice coordinates using the same formula as the Canvas renderer.
// Each renderer must return the same value for the same point.
fn hash2(p: vec2f) -> f32 {
  let i = vec2<i32>(p);
  var h = (bitcast<u32>(i.x) * 0x8da6b343u) ^ (bitcast<u32>(i.y) * 0xd8163841u);
  h = (h ^ (h >> 16u)) * 0x7feb352du;
  h = (h ^ (h >> 15u)) * 0x846ca68bu;
  h = h ^ (h >> 16u);
  return f32(h >> 8u) * (1.0 / 16777216.0);
}

fn vnoise(p: vec2f) -> f32 {
  let i = floor(p);
  let f = fract(p);
  let u = f * f * (3.0 - 2.0 * f);
  return mix(mix(hash2(i), hash2(i + vec2f(1.0, 0.0)), u.x), mix(hash2(i + vec2f(0.0, 1.0)), hash2(i + vec2f(1.0, 1.0)), u.x), u.y);
}

// Coordinate of the device-pixel centre nearest to v, so 1 px lines land on one pixel row.
fn px(v: f32) -> f32 {
  return (floor(v * U.dpr) + 0.5) / U.dpr;
}

// Coverage of a 1 device-pixel line at signed distance d (logical px).
fn hair(d: f32) -> f32 {
  return clamp(1.0 - abs(d) * U.dpr, 0.0, 1.0);
}

// Distance from p to the infinite line through a and b.
fn line_dist(p: vec2f, a: vec2f, b: vec2f) -> f32 {
  let ab = b - a;
  let len = max(length(ab), 1e-4);
  return abs(ab.x * (p.y - a.y) - ab.y * (p.x - a.x)) / len;
}

fn tinted(tint: vec3f) -> vec3f {
  return CANVAS + (tint - vec3f((tint.x + tint.y + tint.z) / 3.0)) * 0.35;
}

// Draw a document page with fine lines.
fn doc_surface(l: vec2f, sz: vec2f, aspect: f32, seed: f32, tint: vec3f) -> vec3f {
  let margin = min(sz.x, sz.y) * 0.16;
  let avail = max(sz - 2.0 * margin, vec2f(6.0));
  var page = avail;
  if (avail.x / avail.y > aspect) {
    page.x = avail.y * aspect;
  } else {
    page.y = avail.x / aspect;
  }
  let p0 = vec2f(px((sz.x - page.x) * 0.5), px((sz.y - page.y) * 0.5));
  let p1 = vec2f(px((sz.x + page.x) * 0.5), px((sz.y + page.y) * 0.5));
  let inset = min(page.x, page.y) * 0.14;
  let c0 = vec2f(px(p0.x + inset), px(p0.y + inset));
  let c1 = vec2f(px(p1.x - inset), px(p1.y - inset));

  let in_page = step(p0.x - 0.5, l.x) * step(l.x, p1.x + 0.5) * step(p0.y - 0.5, l.y) * step(l.y, p1.y + 0.5);
  let in_box = step(c0.x - 0.5, l.x) * step(l.x, c1.x + 0.5) * step(c0.y - 0.5, l.y) * step(l.y, c1.y + 0.5);

  var ink = 0.0;
  // Construction lines: the page and margin edges extended across the whole tile.
  ink = max(ink, 0.55 * max(max(hair(l.x - p0.x), hair(l.x - p1.x)), max(hair(l.y - p0.y), hair(l.y - p1.y))));
  ink = max(ink, 0.4 * max(max(hair(l.x - c0.x), hair(l.x - c1.x)), max(hair(l.y - c0.y), hair(l.y - c1.y))));
  // Page frame and content box at full weight.
  ink = max(ink, in_page * max(max(hair(l.x - p0.x), hair(l.x - p1.x)), max(hair(l.y - p0.y), hair(l.y - p1.y))));
  ink = max(ink, in_page * max(max(hair(l.x - c0.x), hair(l.x - c1.x)), max(hair(l.y - c0.y), hair(l.y - c1.y))));
  // Content-box diagonals, extended to the tile edges.
  let diag = min(line_dist(l, c0, c1), line_dist(l, vec2f(c1.x, c0.y), vec2f(c0.x, c1.y)));
  ink = max(ink, 0.6 * clamp(1.0 - diag * U.dpr, 0.0, 1.0));
  // 3-7 text rules, positions and lengths from the file hash.
  let rules = 3.0 + floor(seed * 4.999);
  let box = c1 - c0;
  let pitch = box.y / (rules + 1.0);
  let k = floor((l.y - c0.y) / pitch + 0.5);
  if (k >= 1.0 && k <= rules) {
    let y = px(c0.y + k * pitch);
    let len = 0.35 + 0.6 * hash1(seed * 53.0 + k);
    let on_rule = step(c0.x, l.x) * step(l.x, c0.x + box.x * len);
    ink = max(ink, in_box * on_rule * hair(l.y - y));
  }
  return mix(tinted(tint), HAIR2, ink);
}

fn peak(offset: u32, bucket: u32) -> f32 {
  let word = peaks[offset + bucket / 4u];
  return f32((word >> ((bucket % 4u) * 8u)) & 0xffu) / 255.0;
}

// Centred mirrored waveform from 256 codec peaks, as lighter-ui draws it and
// layout.js `waveformLayout` lays it out: one hairline stroke every max(2, (w − 40)/256) px
// across w − 40, peaks max-pooled per stroke, half-height 0.36·h, two hairlines of muted ink at
// each end. A waveform that would reach the tile's own label (`t.mark.w` px at the bottom)
// centres in the space above it instead, at the same proportion. `p` is the fragment's
// device-pixel position.
fn audio_surface(t: Tile, p: vec2f, tint: vec3f) -> vec3f {
  let col = tinted(tint);
  let offset = t.info.w;
  if (offset == NONE) {
    return col;
  }
  let d = U.dpr;
  let sz = t.rect.zw;
  let span = sz.x - 40.0;
  let pitch = max(2.0, span / 256.0);
  let columns = max(1.0, floor(span / pitch));
  let x0 = t.rect.x + (sz.x - columns * pitch) * 0.5;
  var mid = sz.y * 0.5;
  var reach = sz.y * 0.36;
  let clear = sz.y - t.mark.w;
  if (mid + reach > clear) {
    let room = max(clear, 0.0);
    mid = room * 0.5;
    reach = min(reach, room * 0.36);
  }
  mid = round((t.rect.y + mid) * d) / d;
  // The stroke whose device-pixel column holds this fragment, if any.
  let ix = floor(p.x);
  let c0 = floor(((ix + 0.5) / d - x0) / pitch);
  var c = -1.0;
  for (var k = 0.0; k < 2.0; k = k + 1.0) {
    let ck = c0 - k;
    let start = round((x0 + ck * pitch) * d);
    if (ck >= 0.0 && ck < columns && ix >= start && ix < start + U.hair) {
      c = ck;
      break;
    }
  }
  if (c < 0.0) {
    return col;
  }
  let n = u32(columns);
  let a = u32(c) * 256u / n;
  let b = min(max((u32(c) + 1u) * 256u / n, a + 1u), 256u);
  var amp = 0.0;
  for (var i = a; i < b; i = i + 1u) {
    amp = max(amp, peak(offset, i));
  }
  let half = max(amp * reach, 0.5);
  let iy = floor(p.y);
  let top = round((mid - half) * d);
  let tip = 2.0 * U.hair;
  let low = round((mid + half) * d - tip);
  if ((iy >= top && iy < top + tip) || (iy >= low && iy < low + tip)) {
    return MUTED;
  }
  if (iy >= top && iy < top + round(2.0 * half * d)) {
    return HAIR3;
  }
  return col;
}

// Sparse 22 px dot grid with a 1 px frame inset 14 px.
fn misc_surface(l: vec2f, sz: vec2f, tint: vec3f) -> vec3f {
  let g = (floor(l / 22.0) + 0.5) * 22.0;
  let dot_cov = clamp((0.8 - distance(l, g)) * U.dpr + 0.5, 0.0, 1.0);
  let f0 = vec2f(px(14.0), px(14.0));
  let f1 = vec2f(px(sz.x - 14.0), px(sz.y - 14.0));
  let inside = step(f0.x - 0.5, l.x) * step(l.x, f1.x + 0.5) * step(f0.y - 0.5, l.y) * step(l.y, f1.y + 0.5);
  let frame = inside * max(max(hair(l.x - f0.x), hair(l.x - f1.x)), max(hair(l.y - f0.y), hair(l.y - f1.y)));
  return mix(tinted(tint), HAIR2, max(dot_cov * 0.9, frame));
}

fn graded(t: Tile, raw: f32) -> f32 {
  let v = raw * t.look.x;
  return mix(v, v * v * (3.0 - 2.0 * v), 0.25);
}

// Atlas level with at most 2 texels per device pixel, so a tile far smaller
// than its preview never shimmers while it resizes.
fn preview_level(t: Tile, sz: vec2f) -> f32 {
  let edge = f32(textureDimensions(previews, 0).x);
  let texels = t.crop.zw * edge / max(sz * U.dpr, vec2f(1.0));
  let ratio = max(texels.x, texels.y);
  return clamp(ceil(log2(max(ratio, 1e-4) / 2.0)), 0.0, max(U.levels - 1.0, 0.0));
}

// One tap: the halftone dots sample the preview at their centres.
fn image_luma(t: Tile, uv01: vec2f, level: f32) -> f32 {
  if (t.info.z == NONE) {
    return 0.3;
  }
  let uv = t.crop.xy + clamp(uv01, vec2f(0.0), vec2f(1.0)) * t.crop.zw;
  return graded(t, textureSampleLevel(previews, samp, uv, i32(t.info.z), level).r);
}

// The continuous image: a 2 × 2 box (4 taps) at the chosen level.
fn image_box(t: Tile, l: vec2f, sz: vec2f, level: f32) -> f32 {
  if (t.info.z == NONE) {
    return 0.3;
  }
  let d = t.crop.zw / max(sz * U.dpr, vec2f(1.0)) * 0.25;
  let uv = t.crop.xy + clamp(l / sz, vec2f(0.0), vec2f(1.0)) * t.crop.zw;
  let layer = i32(t.info.z);
  let a = textureSampleLevel(previews, samp, uv + vec2f(-d.x, -d.y), layer, level).r;
  let b = textureSampleLevel(previews, samp, uv + vec2f(d.x, -d.y), layer, level).r;
  let c = textureSampleLevel(previews, samp, uv + vec2f(-d.x, d.y), layer, level).r;
  let e = textureSampleLevel(previews, samp, uv + vec2f(d.x, d.y), layer, level).r;
  return graded(t, (a + b + c + e) * 0.25);
}

// Curl of a slowly moving value-noise potential: coherent drift of a few px.
fn drift(cc: vec2f) -> vec2f {
  let p = cc * 0.21 + vec2f(U.time * 0.045, U.time * 0.031);
  let e = 0.35;
  let dx = vnoise(p + vec2f(e, 0.0)) - vnoise(p - vec2f(e, 0.0));
  let dy = vnoise(p + vec2f(0.0, e)) - vnoise(p - vec2f(0.0, e));
  return vec2f(dy, -dx) / (2.0 * e) * 1.3 * U.motion;
}

// The develop effect: halftone above the front, dots growing and merging into
// the continuous preview below it, a 0.35 ink hairline at the front.
fn develop(t: Tile, l: vec2f, sz: vec2f, level: f32) -> vec3f {
  let pitch = max(t.anim.w, 1.0);
  let front = t.anim.x;
  let front_y = sz.y * (1.0 - front);
  let cell = floor(l / pitch);
  var cov_best = 0.0;
  var col_best = vec3f(0.0);
  for (var j = -1; j <= 1; j = j + 1) {
    for (var i = -1; i <= 1; i = i + 1) {
      let cc = cell + vec2f(f32(i), f32(j));
      let center = (cc + 0.5) * pitch + drift(cc);
      let lum = image_luma(t, center / sz, level);
      let below = smoothstep(0.0, 9.0, center.y - front_y);
      let near = (1.0 - smoothstep(0.0, 6.0, front_y - center.y)) * step(center.y, front_y) * step(0.001, front);
      let r = mix(sqrt(lum) * 0.48 * pitch, 0.75 * pitch, below);
      let cov = clamp((r - distance(l, center)) * U.dpr + 0.5, 0.0, 1.0);
      if (cov > cov_best) {
        cov_best = cov;
        let faint = vec3f(min(1.0, lum * 0.55 * (1.0 + 0.6 * near)));
        col_best = mix(faint, vec3f(lum), below);
      }
    }
  }
  var col = mix(COMPARTMENT, col_best, cov_best);
  col = mix(col, vec3f(image_box(t, l, sz, level)), smoothstep(4.0, 16.0, l.y - front_y));
  let line_on = step(0.001, front) * step(front, 0.999);
  col = mix(col, INK, 0.35 * hair(l.y - px(front_y)) * line_on);
  return col;
}

// A repeating sweep shows activity without changing the measured progress front.
fn activity(l: vec2f, sz: vec2f, index: u32) -> f32 {
  let phase = fract(U.time / 2.4 + f32(index * 37u % 61u) / 61.0);
  let delta = abs(dot(l / sz, vec2f(0.72, 0.28)) - phase);
  let d = min(delta, 1.0 - delta) / 0.255;
  let band = max(0.0, 1.0 - d * d);
  let r = length((fract(l / 5.0) - 0.5) * 5.0);
  let coverage = clamp((1.2 - r) * U.dpr + 0.5, 0.0, 1.0);
  return band * band * (0.035 + 0.29 * coverage);
}

// The drop entrance (lighter-ui prim.wgsl develop_mask): the tile shows through a 6 px halftone
// whose dots grow, each after a hashed delay, until they merge. Coverage over the canvas.
fn entrance(l: vec2f, appear: f32) -> f32 {
  let pitch = 6.0;
  let cell = floor(l / pitch);
  let center = (cell + 0.5) * pitch;
  let delay = hash2(cell + vec2f(7.0, 3.0)) * 0.4;
  let grow = clamp((appear - delay) / 0.6, 0.0, 1.0);
  let r = grow * pitch * 0.75;
  return clamp((r - distance(l, center)) * U.dpr + 0.5, 0.0, 1.0);
}

@fragment
fn fs(in: VOut) -> @location(0) vec4f {
  let t = tiles[in.id];
  let sz = t.rect.zw;
  let l = in.pos.xy / U.dpr - t.rect.xy;
  let kind = t.info.x;
  let state = t.info.y;

  let level = select(0.0, preview_level(t, sz), t.info.z != NONE);
  var col: vec3f;
  if (state == QUEUED) {
    col = COMPARTMENT;
  } else if (kind == KIND_VISUAL && t.anim.w > 0.0) {
    col = develop(t, l, sz, level);
  } else if (state == ACTIVE) {
    // Rising matte fill for surfaces without a preview.
    col = select(COMPARTMENT, MATTE, l.y >= sz.y * (1.0 - t.anim.x));
  } else if (kind == KIND_VISUAL) {
    col = select(MATTE, vec3f(image_box(t, l, sz, level)), t.info.z != NONE);
  } else if (kind == KIND_DOC) {
    col = doc_surface(l, sz, t.look.z, t.look.y, t.tint.rgb);
  } else if (kind == KIND_AUDIO) {
    col = audio_surface(t, in.pos.xy, t.tint.rgb);
  } else {
    col = misc_surface(l, sz, t.tint.rgb);
  }

  if (state == ACTIVE && U.motion > 0.5 && min(sz.x, sz.y) >= 32.0) {
    col = mix(col, vec3f(140.0, 147.0, 157.0) / 255.0, activity(l, sz, in.id));
  }
  if (state == ERROR) {
    col = mix(col, HAIR3, clamp(1.0 - line_dist(l, vec2f(0.0), sz) * U.dpr, 0.0, 1.0));
  }
  if (t.anim.y < 1.0) {
    col = mix(CANVAS, col, entrance(l, t.anim.y));
  }
  col = col * (1.0 + 0.18 * t.anim.z);

  // Override pip: 3 px across, centred at (right − 11, top + 12).
  let pip_c = vec2f(sz.x - 11.0, 12.0);
  let pip = clamp((1.5 - distance(l, pip_c)) * U.dpr + 0.5, 0.0, 1.0) * t.mark.x;
  col = mix(col, FRONTIER, pip);

  col = mix(CANVAS, col, t.tint.a);

  // Whole device pixels: the hairline is max(1, floor(s + 0.25)) px.
  let seam_w = U.hair / U.dpr;

  // Selection frame and focus underline: 1 px of primary ink.
  let edge = min(min(l.x, sz.x - l.x), min(l.y, sz.y - l.y));
  col = mix(col, INK, t.look.w * step(edge, seam_w));
  col = mix(col, INK, t.mark.y * step(sz.y - l.y, seam_w));

  // Seams to the right and below (not on the slab edge).
  let seams = u32(t.mark.z + 0.5);
  let right = f32((seams & 1u) != 0u) * step(sz.x - l.x, seam_w);
  let bottom = f32((seams & 2u) != 0u) * step(sz.y - l.y, seam_w);
  // Seams around the hovered tile (its own and its neighbours') light to hairline_2.
  let g = l + t.rect.xy;
  let hv = U.hover;
  let near = step(hv.x - seam_w, g.x) * step(g.x, hv.x + hv.z + seam_w) * step(hv.y - seam_w, g.y) * step(g.y, hv.y + hv.w + seam_w) * step(0.0001, hv.z);
  col = mix(col, mix(HAIR1, HAIR2, near), max(right, bottom) * (1.0 - step(0.001, t.look.w)));

  return vec4f(col, 1.0);
}
