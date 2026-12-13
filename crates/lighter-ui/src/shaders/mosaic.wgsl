// MICRO_MOSAIC: one compute pass that folds packed cells into
// on-screen squares, then one instanced draw whose vertex shader builds each square from
// `instance_index`. Cell layout: see `cells.rs`.
//
// Square word (output of `reduce`):
//   bits 0..7   finished fraction (0..255)
//   bits 8..9   0 all queued, 1 any active, 2 finished/mixed, 3 mostly errors
//   bit  10     any override pip
//   bits 11..18 mean savings % of saved files, or 255 when all finished are AlreadyOptimal
//   bits 19..26 luma hash of the first file
//   bits 27..31 max decay

struct Band {
    grid: vec4<f32>,   // origin x, origin y, pitch, cell (px)
    clip: vec4<f32>,   // x0, y0, x1, y1 (px)
    tint: vec4<f32>,   // rgb, opacity
    shape_info: vec4<u32>, // minor | order << 31 (1 = row-major), first square, squares, files per square
    files: vec4<u32>,  // first slot, file count, group, flags (bit 0: identity permutation)
};

struct Params {
    viewport: vec2<f32>,
    scale: f32,
    time: f32,
    band_count: u32,
    total_squares: u32,
    alpha: f32,
    reduced: u32,
    // x: window corner radius px (0 = the OS shapes the window), y/z: window size px.
    shape: vec4<f32>,
};

@group(0) @binding(0) var<uniform> prm: Params;
@group(0) @binding(1) var<storage, read> bands: array<Band>;
@group(0) @binding(2) var<storage, read> cells: array<u32>;
@group(0) @binding(3) var<storage, read> perm: array<u32>;
@group(0) @binding(4) var<storage, read_write> squares: array<u32>;
// The same buffer, read-only for the vertex stage (separate binding: vertex shaders cannot
// declare writable storage).
@group(0) @binding(5) var<storage, read> squares_ro: array<u32>;

fn band_of(square: u32) -> u32 {
    var lo = 0u;
    var hi = prm.band_count;
    loop {
        if (hi - lo <= 1u) {
            break;
        }
        let mid = (lo + hi) / 2u;
        if (bands[mid].shape_info.y <= square) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    return lo;
}

@compute @workgroup_size(64)
fn reduce(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    if (i >= prm.total_squares) {
        return;
    }
    let b = bands[band_of(i)];
    let rank = i - b.shape_info.y;
    let k = max(b.shape_info.w, 1u);
    let first = rank * k;
    let count = min(k, b.files.y - min(first, b.files.y));
    let identity = (b.files.w & 1u) != 0u;
    var n_active = 0u;
    var finished = 0u;
    var errors = 0u;
    var optimal = 0u;
    var saved_sum = 0u;
    var saved_n = 0u;
    var pip = 0u;
    var decay = 0u;
    var hash = 0u;
    for (var j = 0u; j < count; j = j + 1u) {
        let slot = b.files.x + first + j;
        var idx = slot;
        if (!identity) {
            idx = perm[slot];
        }
        let c = cells[idx];
        let state = (c >> 8u) & 3u;
        let value = (c >> 11u) & 255u;
        if (j == 0u) {
            hash = (c >> 19u) & 255u;
        }
        pip = pip | ((c >> 10u) & 1u);
        decay = max(decay, (c >> 27u) & 31u);
        if (state == 1u) {
            n_active = n_active + 1u;
        } else if (state == 2u) {
            finished = finished + 1u;
            saved_sum = saved_sum + min(value, 100u);
            saved_n = saved_n + 1u;
        } else if (state == 3u) {
            finished = finished + 1u;
            if (value == 255u) {
                errors = errors + 1u;
            } else {
                optimal = optimal + 1u;
            }
        }
    }
    var kind = 0u;
    if (n_active > 0u) {
        kind = 1u;
    } else if (finished > 0u) {
        kind = 2u;
        if (errors * 2u > finished) {
            kind = 3u;
        }
    }
    var savings = 255u;
    if (saved_n > 0u) {
        savings = saved_sum / saved_n;
    }
    let frac = (finished * 255u) / max(count, 1u);
    squares[i] = frac | (kind << 8u) | (pip << 10u) | (savings << 11u) | (hash << 19u) | (decay << 27u);
}

struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) @interpolate(flat) color: vec4<f32>,
    @location(1) @interpolate(flat) clip: vec4<f32>,
    // Pixel-aligned tile origin and extent. Short lines have slightly larger cells.
    @location(2) @interpolate(flat) quad: vec4<f32>,
    // 0 plain, 1 error, 2 queued. A negative value encodes the running phase.
    @location(3) @interpolate(flat) mode: f32,
};

const QUEUED: vec3<f32> = vec3<f32>(0.0667, 0.0667, 0.0706);    // #111112
const FAILED: vec3<f32> = vec3<f32>(0.32, 0.205, 0.215);
const FRONTIER: vec3<f32> = vec3<f32>(0.9804, 0.9804, 0.9804);  // #FAFAFA
const HAIRLINE_1: vec3<f32> = vec3<f32>(0.1490, 0.1490, 0.1569); // #262628
const HAIRLINE_2: vec3<f32> = vec3<f32>(0.1961, 0.1961, 0.2078); // #323235

@vertex
fn vs_square(@builtin(vertex_index) vi: u32, @builtin(instance_index) ii: u32) -> VOut {
    var out: VOut;
    let b = bands[band_of(ii)];
    let rank = ii - b.shape_info.y;
    let minor = max(b.shape_info.x & 0x7FFFFFFFu, 1u);
    let row_major = (b.shape_info.x >> 31u) != 0u;
    // Share the remainder among the first lines. Derive both edges independently
    // from the band, so even the last file touches the shell at fractional DPI.
    let count = b.shape_info.z;
    let major = (count + minor - 1u) / minor;
    let n = count / major;
    let extra = count % major;
    let wide = extra * (n + 1u);
    let line = select(extra + (rank - min(rank, wide)) / n, rank / (n + 1u), rank < wide);
    let slot = rank - line * n - min(line, extra);
    let slots = n + u32(line < extra);
    let index = select(vec2<u32>(line, slot), vec2<u32>(slot, line), row_major);
    let dims = select(vec2<u32>(major, slots), vec2<u32>(slots, major), row_major);
    let extent = vec2<u32>(b.clip.zw - b.clip.xy);
    let start = (index * extent + dims / 2u) / dims;
    let end = ((index + vec2<u32>(1u)) * extent + dims / 2u) / dims;
    let origin = b.clip.xy + vec2<f32>(start);
    // Only interior boundaries have gutters. Preserve the full shell at both edges.
    let pitch = vec2<f32>(end - start);
    let gap = min(vec2<f32>(b.grid.z - b.grid.w), max(pitch - 1.0, vec2<f32>(0.0)));
    let size = pitch - select(vec2<f32>(0.0), gap, end < extent);

    let s = squares_ro[ii];
    let frac = f32(s & 255u) / 255.0;
    let kind = (s >> 8u) & 3u;
    let savings = (s >> 11u) & 255u;
    let hash = f32((s >> 19u) & 255u) / 255.0;
    let decay = select(f32((s >> 27u) & 31u) / 31.0, 0.0, prm.reduced != 0u);
    let tint = b.tint.rgb;
    var rgb = QUEUED;
    var mode = 0.0;
    if (kind == 0u && b.grid.z > b.grid.w) {
        mode = 2.0;
    } else if (kind == 1u) {
        var shimmer = 1.0;
        if (prm.reduced == 0u) {
            if (min(size.x, size.y) >= 32.0 * prm.scale) {
                shimmer = 0.96;
                let phase = fract(prm.time / 2.4 + f32(ii % 61u * 37u % 61u) / 61.0);
                mode = -1.0 - phase;
            } else {
                shimmer = 0.91 + 0.09 * sin(prm.time * 15.70796 + hash * 6.2831853);
            }
        }
        rgb = FRONTIER * shimmer;
    } else if (kind == 2u) {
        // AlreadyOptimal: flat tint × 0.9; saved: 1.5 × tint × hash × savings.
        var done = tint * 0.9;
        if (savings <= 100u) {
            done = 1.5 * tint * (0.62 + 0.55 * hash) * (1.0 + 0.22 * f32(savings) / 100.0);
        }
        rgb = mix(QUEUED, min(done, vec3<f32>(1.0)), frac);
    } else if (kind == 3u) {
        rgb = mix(QUEUED, FAILED, frac);
        if (b.grid.w >= 6.0 * prm.scale) {
            mode = 1.0;
        }
    }
    let corner = vec2<f32>(f32(vi & 1u), f32((vi >> 1u) & 1u));
    let px = origin + corner * select(size, pitch, mode > 1.5);
    out.pos = vec4<f32>(px.x / prm.viewport.x * 2.0 - 1.0, 1.0 - px.y / prm.viewport.y * 2.0, 0.0, 1.0);
    rgb = min(rgb + vec3<f32>(0.5 * decay), vec3<f32>(1.0));
    out.color = vec4<f32>(rgb, b.tint.a * prm.alpha);
    out.clip = b.clip;
    out.quad = vec4<f32>(origin, size);
    out.mode = mode;
    return out;
}

@fragment
fn fs_square(in: VOut) -> @location(0) vec4<f32> {
    let pos = in.pos.xy;
    if (pos.x < in.clip.x || pos.y < in.clip.y || pos.x >= in.clip.z || pos.y >= in.clip.w) {
        discard;
    }
    var rgb = in.color.rgb;
    let local = pos - in.quad.xy;
    let hairline = max(floor(prm.scale + 0.25), 1.0);
    let size = in.quad.zw;
    if (in.mode < 0.0) {
        let coverage = activity_coverage(local, size, prm.scale, -1.0 - in.mode);
        rgb = mix(rgb, vec3<f32>(140.0, 147.0, 157.0) / 255.0, coverage);
    } else if (in.mode > 1.5) {
        if (any(local >= size)) {
            rgb = HAIRLINE_1;
        }
    } else if (in.mode > 0.5) {
        let d = abs(dot(local, size.yx) - size.x * size.y) / length(size);
        let line = clamp(0.5 + 0.5 * hairline - d, 0.0, 1.0);
        rgb = mix(rgb, HAIRLINE_2, line);
    }
    var a = in.color.a;
    if (prm.shape.x > 0.0) {
        let half = prm.shape.yz * 0.5;
        let q = abs(pos - half) - half + vec2<f32>(prm.shape.x);
        let d = length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - prm.shape.x;
        a = a * clamp(0.5 - d, 0.0, 1.0);
    }
    return vec4<f32>(rgb * a, a);
}
