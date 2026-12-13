// Instanced SDF primitives: rects, circles, rings, lines, glyphs, soft shadows, the gear,
// previews, the develop halftone, the idle dot field and the misc dot grid.
//
// Coordinates are physical pixels with the origin at the top-left. Colors are sRGB-encoded and
// composited in sRGB space; the fragment shader returns premultiplied alpha.
// Layout must match `scene::Prim` (128 bytes) and `render::Globals`.

const K_RECT: u32 = 0u;
const K_CIRCLE: u32 = 1u;
const K_LINE: u32 = 2u;
const K_GLYPH: u32 = 3u;
const K_SHADOW: u32 = 4u;
const K_GEAR: u32 = 5u;
const K_IMAGE: u32 = 6u;
const K_DEVELOP: u32 = 7u;
const K_FIELD: u32 = 8u;
const K_DOT_GRID: u32 = 9u;
const K_COLOR_IMAGE: u32 = 10u;
const K_ACTIVITY: u32 = 11u;

const DEVELOP_BG: vec3<f32> = vec3<f32>(0.0667, 0.0667, 0.0706); // control_compartment #111112

struct Globals {
    viewport: vec2<f32>,
    scale: f32,
    time: f32,
    // x: window corner radius px (0 = the OS shapes the window), y/z: window size px.
    shape: vec4<f32>,
    // x/y: glyph atlas size, z/w: preview atlas size.
    atlas: vec4<f32>,
};

struct Prim {
    rect: vec4<f32>,
    color: vec4<f32>,
    p0: vec4<f32>,
    p1: vec4<f32>,
    p2: vec4<f32>,
    clip: vec4<f32>,
    mask: vec4<f32>,
    kind: u32,
    flags: u32,
    // Kind-specific scalars (field: mask ellipse radii px).
    extra: vec2<f32>,
};

@group(0) @binding(0) var<uniform> g: Globals;
@group(0) @binding(1) var<storage, read> prims: array<Prim>;
@group(0) @binding(2) var glyph_atlas: texture_2d<f32>;
@group(0) @binding(3) var preview_atlas: texture_2d<f32>;
@group(0) @binding(4) var lin: sampler;
@group(0) @binding(5) var original: texture_2d<f32>;
@group(0) @binding(6) var result_image: texture_2d<f32>;

struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) @interpolate(flat) idx: u32,
};

@vertex
fn vs_main(@builtin(vertex_index) vi: u32, @builtin(instance_index) ii: u32) -> VOut {
    let p = prims[ii];
    let corner = vec2<f32>(f32(vi & 1u), f32((vi >> 1u) & 1u));
    var r = p.rect;
    if (p.kind == K_RECT || p.kind == K_CIRCLE || p.kind == K_GEAR) {
        r = vec4<f32>(r.xy - vec2<f32>(1.0), r.zw + vec2<f32>(2.0));
    }
    // Never rasterize outside the clip rectangle.
    let lo = max(r.xy, p.clip.xy);
    let hi = max(min(r.xy + r.zw, p.clip.zw), lo);
    let px = mix(lo, hi, corner);
    var out: VOut;
    out.pos = vec4<f32>(px.x / g.viewport.x * 2.0 - 1.0, 1.0 - px.y / g.viewport.y * 2.0, 0.0, 1.0);
    out.idx = ii;
    return out;
}

fn sd_round_box(p: vec2<f32>, half: vec2<f32>, r: f32) -> f32 {
    let q = abs(p) - half + vec2<f32>(r);
    return length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - r;
}

fn sd_segment(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>) -> f32 {
    let pa = p - a;
    let ba = b - a;
    let h = clamp(dot(pa, ba) / max(dot(ba, ba), 1e-6), 0.0, 1.0);
    return length(pa - ba * h);
}

fn hash21(p: vec2<f32>) -> f32 {
    // The CPU uses this same wrapping integer hash. Keep only the exact 24 bits of f32.
    let i = bitcast<vec2<u32>>(vec2<i32>(p));
    var h = (i.x * 0x8da6b343u) ^ (i.y * 0xd8163841u);
    h = (h ^ (h >> 16u)) * 0x7feb352du;
    h = (h ^ (h >> 15u)) * 0x846ca68bu;
    h = h ^ (h >> 16u);
    return f32(h >> 8u) * (1.0 / 16777216.0);
}

fn vnoise(p: vec2<f32>) -> f32 {
    let i = floor(p);
    let f = fract(p);
    let u = f * f * (3.0 - 2.0 * f);
    let a = hash21(i);
    let b = hash21(i + vec2<f32>(1.0, 0.0));
    let c = hash21(i + vec2<f32>(0.0, 1.0));
    let d = hash21(i + vec2<f32>(1.0, 1.0));
    return mix(mix(a, b, u.x), mix(c, d, u.x), u.y);
}

fn erf_approx(x: f32) -> f32 {
    let s = sign(x);
    let a = abs(x);
    var r = 1.0 + (0.278393 + (0.230389 + 0.078108 * (a * a)) * a) * a;
    r = r * r;
    return s - s / (r * r);
}

// Previews are stored as Rec. 709 luma. Mild S-curve, black veil, completion pulse; must match
// `preview::s_curve`.
fn grade(l: f32, veil: f32, curve: f32, pulse: f32) -> vec3<f32> {
    var v = mix(l, l * l * (3.0 - 2.0 * l), curve);
    v = v * (1.0 - veil) * (1.0 + pulse);
    return vec3<f32>(clamp(v, 0.0, 1.0));
}

fn preview_at(uv_px: vec2<f32>) -> f32 {
    return textureSampleLevel(preview_atlas, lin, uv_px / g.atlas.zw, 0.0).r;
}

// A 2 × 2 box over the pixel's footprint: four bilinear taps a quarter footprint from the
// centre, clamped to the preview's texels. The CPU picks the atlas level (e, ½ or ¼) with at
// most 2 texels per pixel, so this filters minification without shimmer.
fn preview_box(uv_px: vec2<f32>, footprint: vec2<f32>, lo: vec2<f32>, hi: vec2<f32>) -> f32 {
    let o = footprint * 0.25;
    let a = preview_at(clamp(uv_px + vec2<f32>(-o.x, -o.y), lo, hi));
    let b = preview_at(clamp(uv_px + vec2<f32>(o.x, -o.y), lo, hi));
    let c = preview_at(clamp(uv_px + vec2<f32>(-o.x, o.y), lo, hi));
    let d = preview_at(clamp(uv_px + o, lo, hi));
    return 0.25 * (a + b + c + d);
}

fn window_mask(pos: vec2<f32>) -> f32 {
    if (g.shape.x <= 0.0) {
        return 1.0;
    }
    let half = g.shape.yz * 0.5;
    let d = sd_round_box(pos - half, half, g.shape.x);
    return clamp(0.5 - d, 0.0, 1.0);
}

// Halftone entrance: every cell's dot grows (with a hashed delay) until the cells merge.
fn develop_mask(m: vec4<f32>, pos: vec2<f32>) -> f32 {
    if (m.x >= 1.0) {
        return 1.0;
    }
    let local = pos - m.zw;
    let cell = floor(local / m.y);
    let center = (cell + vec2<f32>(0.5)) * m.y;
    let delay = hash21(cell + vec2<f32>(7.0, 3.0)) * 0.4;
    let grow = clamp((m.x - delay) / 0.6, 0.0, 1.0);
    let r = grow * m.y * 0.75;
    return clamp(r - length(local - center) + 0.5, 0.0, 1.0);
}

fn rect_coverage(p: Prim, pos: vec2<f32>) -> f32 {
    let half = p.rect.zw * 0.5;
    let center = p.rect.xy + half;
    let radius = min(p.p0.x, min(half.x, half.y));
    let d = sd_round_box(pos - center, half, radius);
    let fill = clamp(0.5 - d, 0.0, 1.0);
    if (p.p0.y > 0.0) {
        return fill - clamp(0.5 - (d + p.p0.y), 0.0, 1.0);
    }
    return fill;
}

fn circle_coverage(p: Prim, pos: vec2<f32>) -> f32 {
    let center = p.rect.xy + p.rect.zw * 0.5;
    let radius = p.rect.z * 0.5;
    let d = length(pos - center) - radius;
    if (p.p0.y > 0.0) {
        return clamp(p.p0.y * 0.5 + 0.5 - abs(d), 0.0, 1.0);
    }
    return clamp(0.5 - d, 0.0, 1.0);
}

fn smin(a: f32, b: f32, k: f32) -> f32 {
    let h = clamp(0.5 + 0.5 * (b - a) / k, 0.0, 1.0);
    return mix(b, a, h) - k * h * (1.0 - h);
}

// Outline gear: a body circle unioned (smoothly, so the valleys are rounded) with six
// rounded-box teeth, stroked at 1 device-snapped logical px, plus the open centre ring.
fn gear_coverage(p: Prim, pos: vec2<f32>) -> f32 {
    let s = p.p0.y;
    let w = max(floor(s + 0.25), 1.0) / s;
    let outer = p.p0.z - w * 0.5;
    let root = outer * 0.72;
    let center = p.rect.xy + p.rect.zw * 0.5;
    let rot = p.p0.x;
    let cs = cos(-rot);
    let sn = sin(-rot);
    let d0 = (pos - center) / s;
    let q = vec2<f32>(d0.x * cs - d0.y * sn, d0.x * sn + d0.y * cs);
    let r = length(q);
    // Fold into one 60° sector; teeth point up/down at rest (render 01).
    let sector = 1.0471976;
    let a = atan2(q.y, q.x) + 1.5707963;
    let af = a - sector * round(a / sector);
    let qs = vec2<f32>(r * cos(af), r * sin(af));
    // Teeth start well inside the body so no trace of the body circle survives under them.
    let tooth_len = outer - root + 2.0;
    let tooth = sd_round_box(qs - vec2<f32>(outer - tooth_len * 0.5, 0.0), vec2<f32>(tooth_len * 0.5, outer * 0.3), 0.75);
    let d = smin(r - root, tooth, 0.8);
    let outline = clamp((w * 0.5 - abs(d)) * s + 0.5, 0.0, 1.0);
    let ring = clamp((w * 0.5 - abs(r - 2.5)) * s + 0.5, 0.0, 1.0);
    return max(outline, ring);
}

// @media-begin
fn develop_color(p: Prim, pos: vec2<f32>) -> vec4<f32> {
    let front = p.p0.x;
    let structure = p.p0.y;
    let pitch = p.p0.z;
    let seed = p.p0.w;
    let still = (p.flags & 1u) != 0u;
    let has_preview = (p.flags & 2u) != 0u;
    let t = select(g.time, 0.0, still);
    let size = p.rect.zw;
    let local = pos - p.rect.xy;
    let front_y = size.y * (1.0 - front);
    let band_px = 6.0 * g.scale;

    var ink_a = 0.0;
    var ink_rgb = vec3<f32>(0.0);
    let base_cell = floor(local / pitch);
    let f = fract(local / pitch);
    let dir = select(vec2<f32>(-1.0), vec2<f32>(0.0), f >= vec2<f32>(0.5));
    for (var j = 0; j < 4; j = j + 1) {
        let cell = base_cell + dir + vec2<f32>(f32(j & 1), f32(j >> 1));
        // Low-frequency, low-amplitude drift (±0.15 pitch) so neighbouring columns move together.
        let drift = vec2<f32>(
            vnoise(cell * 0.09 + vec2<f32>(seed, t * 0.21)) - 0.5,
            vnoise(cell * 0.09 + vec2<f32>(t * 0.19, seed + 11.0)) - 0.5
        ) * pitch * 0.3;
        let c = (cell + vec2<f32>(0.5)) * pitch + drift;
        let aura = vnoise(cell * 0.11 + vec2<f32>(seed * 3.1 + t * 0.12, t * 0.08));
        var lum = aura * aura * 0.55;
        var img = vec3<f32>(0.0);
        if (has_preview) {
            let uv = mix(p.p1.xy, p.p1.zw, clamp(c / size, vec2<f32>(0.0), vec2<f32>(1.0)));
            img = grade(preview_at(uv), p.p2.x, p.p2.y, 0.0);
            // Halftone tone from the veiled preview, normalised so mid-greys read.
            let l = clamp(img.r / max(1.0 - p.p2.x, 0.2), 0.0, 1.0);
            lum = mix(lum, l, structure);
        }
        let below = clamp((c.y - front_y) / (pitch * 5.0), 0.0, 1.0);
        let r = mix(sqrt(lum) * 0.48 * pitch, pitch * 0.75, below);
        let cov = clamp(r - length(local - c) + 0.5, 0.0, 1.0);
        let near_front = select(0.0, 1.0, c.y < front_y && c.y > front_y - band_px);
        let a_dot = cov * select(0.55, 1.0, c.y >= front_y) * (1.0 + 0.6 * near_front);
        let dot_rgb = mix(vec3<f32>(0.957, 0.957, 0.961) * 0.42, img, below);
        if (a_dot > ink_a) {
            ink_a = a_dot;
            ink_rgb = dot_rgb;
        }
    }
    var rgb = mix(DEVELOP_BG, ink_rgb, clamp(ink_a, 0.0, 1.0));
    // Below the front the dots resolve into the continuous preview.
    if (has_preview) {
        let resolve = smoothstep(pitch * 2.0, pitch * 7.0, local.y - front_y);
        let uv = mix(p.p1.xy, p.p1.zw, clamp(local / size, vec2<f32>(0.0), vec2<f32>(1.0)));
        let footprint = abs(p.p1.zw - p.p1.xy) / max(size, vec2<f32>(1.0));
        let cont = grade(preview_box(uv, footprint, p.p1.xy, p.p1.zw), p.p2.x, p.p2.y, p.p2.z);
        rgb = mix(rgb, cont, resolve);
    }
    // The front: a 1 px primary-ink line at 0.35.
    if (front > 0.0 && front < 1.0) {
        let line = clamp(max(floor(g.scale + 0.25), 1.0) * 0.5 + 0.5 - abs(local.y - front_y), 0.0, 1.0);
        rgb = mix(rgb, vec3<f32>(0.957, 0.957, 0.961), line * 0.35);
    }
    return vec4<f32>(rgb, p.color.a);
}
// @media-end

// The IDLE dot field. The primitive covers only the part of the slab where
// dots can show; the lattice and mask are anchored on the slab centre (p2.xy), the mask radii
// are `extra`, and the title/hint knockout is one R8 multiplier per dot in the glyph atlas.
fn field_color(p: Prim, pos: vec2<f32>) -> vec4<f32> {
    let pitch = p.p0.x;
    let k = clamp(p.p0.z, 0.0, 0.95);
    let gain = p.p0.w;
    let still = (p.flags & 1u) != 0u;
    let c = p.p2.xy;
    // Undo the contraction to find the dot in grid space, then map it back.
    let q = c + (pos - c) / (1.0 - k);
    let n = round((q - c) / pitch);
    let dot_q = c + n * pitch;
    let dot_p = c + (dot_q - c) * (1.0 - k);

    // Plateau, then a soft edge inside the ellipse (profile fitted to render 01).
    let e = length((dot_q - c) / max(p.extra, vec2<f32>(1.0)));
    var mask = 1.0 - smoothstep(0.45, 0.9, e);
    if (!still) {
        let phase = g.time / 7.0;
        mask = mask * (1.0 + 0.1 * (2.0 * vnoise(n * 0.09 + vec2<f32>(phase, phase * 0.61)) - 1.0));
    }
    // Radial intro from the centre.
    mask = mask * clamp((p.p1.w * 1.3 - e) / 0.3, 0.0, 1.0);
    // Glyph-hugging knockout around the title and hint ink.
    if ((p.flags >> 31u) != 0u) {
        let cols = i32((p.flags >> 1u) & 0x7Fu);
        let rows = i32((p.flags >> 8u) & 0x7Fu);
        let n0 = vec2<i32>(i32((p.flags >> 15u) & 0xFFu) - 128, i32((p.flags >> 23u) & 0xFFu) - 128);
        let rel = vec2<i32>(n) - n0;
        if (rel.x >= 0 && rel.y >= 0 && rel.x < cols && rel.y < rows) {
            mask = mask * textureLoad(glyph_atlas, vec2<i32>(p.p2.zw) + rel, 0).r;
        }
    }
    let lens = (1.0 - smoothstep(0.0, 150.0 * g.scale, length(dot_p - p.p1.xy))) * p.p1.z;
    let alpha = (p.color.a * gain + 0.22 * lens) * mask;
    let radius = p.p0.y + 0.45 * g.scale * lens;
    let cov = clamp(radius - length(pos - dot_p) + 0.5, 0.0, 1.0);
    return vec4<f32>(p.color.rgb, alpha * cov);
}

fn dot_grid_coverage(p: Prim, pos: vec2<f32>) -> f32 {
    let pitch = p.p0.x;
    let local = pos - p.rect.xy;
    let n = floor(local / pitch);
    let c = floor((n + vec2<f32>(0.5)) * pitch) + vec2<f32>(0.5);
    return clamp(p.p0.y - length(local - c) + 0.5, 0.0, 1.0);
}

@fragment
fn fs_main(in: VOut) -> @location(0) vec4<f32> {
    let p = prims[in.idx];
    let pos = in.pos.xy;
    var c = vec4<f32>(p.color.rgb, 0.0);
    switch p.kind {
        case K_RECT: {
            c.a = p.color.a * rect_coverage(p, pos);
        }
        case K_CIRCLE: {
            c.a = p.color.a * circle_coverage(p, pos);
        }
        case K_LINE: {
            let d = sd_segment(pos, p.p0.xy, p.p0.zw) - p.p1.x * 0.5;
            c.a = p.color.a * clamp(0.5 - d, 0.0, 1.0);
        }
        case K_GLYPH: {
            let uv = vec2<i32>(p.p1.xy + (pos - p.rect.xy));
            c.a = p.color.a * textureLoad(glyph_atlas, uv, 0).r;
        }
        case K_SHADOW: {
            let k = 1.0 / (1.41421356 * max(p.p1.x, 0.01));
            let ix = 0.5 * (erf_approx((pos.x - p.p0.x) * k) - erf_approx((pos.x - p.p0.z) * k));
            let iy = 0.5 * (erf_approx((pos.y - p.p0.y) * k) - erf_approx((pos.y - p.p0.w) * k));
            c.a = p.color.a * clamp(ix * iy, 0.0, 1.0);
        }
        case K_GEAR: {
            c.a = p.color.a * gear_coverage(p, pos);
        }
        // @media-begin
        case K_IMAGE: {
            let local = clamp((pos - p.rect.xy) / p.rect.zw, vec2<f32>(0.0), vec2<f32>(1.0));
            let uv = mix(p.p1.xy, p.p1.zw, local);
            let footprint = abs(p.p1.zw - p.p1.xy) / max(p.rect.zw, vec2<f32>(1.0));
            c = vec4<f32>(grade(preview_box(uv, footprint, p.p1.xy, p.p1.zw), p.p0.x, p.p0.y, p.p0.z), p.color.a);
        }
        case K_DEVELOP: {
            c = develop_color(p, pos);
        }
        case K_COLOR_IMAGE: {
            var uv = (pos - p.rect.xy) / p.rect.zw;
            let right = (p.flags & 1u) != 0u;
            if ((p.flags & 2u) != 0u) {
                let size = vec2<f32>(select(textureDimensions(original), textureDimensions(result_image), right));
                uv = (floor(uv * size) + vec2<f32>(0.5)) / size;
            }
            if (right) {
                c = textureSampleLevel(result_image, lin, uv, 0.0);
            } else {
                c = textureSampleLevel(original, lin, uv, 0.0);
            }
            c.a *= p.color.a;
        }
        // @media-end
        case K_FIELD: {
            c = field_color(p, pos);
        }
        case K_ACTIVITY: {
            c.a = p.color.a * activity_coverage(pos - p.rect.xy, p.rect.zw, g.scale, p.p0.x);
        }
        case K_DOT_GRID: {
            c.a = p.color.a * dot_grid_coverage(p, pos);
        }
        default: {}
    }
    c.a = c.a * develop_mask(p.mask, pos) * window_mask(pos);
    return vec4<f32>(c.rgb * c.a, c.a);
}
