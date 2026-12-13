// IDLE / DRAG_OVER reactive dot matrix, the same definition as
// lighter-ui's prim.wgsl `field_color`. Two quads: the mask ellipse's box (centre ± 0.9 radii)
// and, while the pointer is over the slab, the lens box (pointer ± 150). Each fragment finds its
// lattice dot analytically; everything is in device pixels.

struct Field {
  size: vec2f,      // stage, device px
  center: vec2f,    // lattice origin: floor(size / 2) + 0.5
  radii: vec2f,     // mask ellipse radii, device px (DRAG_OVER already applied)
  pointer: vec2f,   // lens centre, device px
  pitch: f32,       // max(2, round(14·s))
  radius: f32,      // dot radius, device px
  scale: f32,       // s
  time: f32,        // seconds
  lens: f32,        // 0..1 lens strength
  gather: f32,      // 0..0.95 drop collapse toward the centre
  alpha: f32,       // centre alpha: 0.16, 0.35 in DRAG_OVER
  fade: f32,        // whole-field multiplier (fade out, collapse, receding under the compartment)
  intro: f32,       // 0..1 eased open
  motion: f32,      // 0 with reduced motion: no breathing
  knock_lo: f32,    // knockout ramp 4k .. 6k, logical px
  knock_hi: f32,
  knock_range: f32, // logical px that 1.0 in the distance texture stands for
  pad0: f32,
  pad1: f32,
  pad2: f32,
  kbox: vec4f,      // distance texture rect, logical px: x0, y0, x1, y1 (empty: no knockout)
  quad0: vec4f,     // ellipse box, device px: x0, y0, x1, y1
  quad1: vec4f,     // lens box, device px (empty when the lens is off)
};

@group(0) @binding(0) var<uniform> F: Field;
@group(0) @binding(1) var knock_tex: texture_2d<f32>;
@group(0) @binding(2) var knock_samp: sampler;

const INK: vec3f = vec3f(0.9569, 0.9569, 0.9608);

// Hash integer lattice coordinates using the same formula as the Canvas renderer.
// Each renderer must return the same value for the same point.
fn hash21(p: vec2f) -> f32 {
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
  let a = hash21(i);
  let b = hash21(i + vec2f(1.0, 0.0));
  let c = hash21(i + vec2f(0.0, 1.0));
  let d = hash21(i + vec2f(1.0, 1.0));
  return mix(mix(a, b, u.x), mix(c, d, u.x), u.y);
}

struct VOut {
  @builtin(position) pos: vec4f,
  @location(0) @interpolate(flat) lens_quad: f32,
};

@vertex
fn vs(@builtin(vertex_index) vi: u32, @builtin(instance_index) ii: u32) -> VOut {
  // One triangle strip per instance.
  let corner = vec2f(f32(vi & 1u), f32((vi >> 1u) & 1u));
  let q = select(F.quad0, F.quad1, ii == 1u);
  let p = mix(q.xy, q.zw, corner);
  var o: VOut;
  o.pos = vec4f(p.x / F.size.x * 2.0 - 1.0, 1.0 - p.y / F.size.y * 2.0, 0.0, 1.0);
  o.lens_quad = f32(ii);
  return o;
}

@fragment
fn fs(in: VOut) -> @location(0) vec4f {
  let pos = in.pos.xy;
  // The lens quad skips what the ellipse quad already drew, so nothing blends twice.
  if (in.lens_quad > 0.5 && all(pos >= F.quad0.xy) && all(pos < F.quad0.zw)) {
    discard;
  }
  let c = F.center;
  let s = 1.0 - F.gather;
  // Undo the gather to find the dot in lattice space, then map it back.
  let q = c + (pos - c) / s;
  let n = round((q - c) / F.pitch);
  let dot_q = c + n * F.pitch;
  let dot_p = c + (dot_q - c) * s;

  // Keep the centre flat to 0.45 of the ellipse and fade to zero at 0.9.
  let e = length((dot_q - c) / max(F.radii, vec2f(1.0)));
  var mask = 1.0 - smoothstep(0.45, 0.9, e);
  if (F.motion > 0.5) {
    let phase = F.time / 7.0;
    mask = mask * (1.0 + 0.1 * (2.0 * vnoise(n * 0.09 + vec2f(phase, phase * 0.61)) - 1.0));
  }
  let lens = (1.0 - smoothstep(0.0, 150.0 * F.scale, length(dot_p - F.pointer))) * F.lens;
  var alpha = F.alpha * mask + 0.22 * lens;
  // Radial intro from the centre.
  alpha = alpha * clamp((F.intro * 1.3 - e) / 0.3, 0.0, 1.0);

  // Knockout hugging the title and hint ink: smoothstep(4k, 6k, distance to the ink).
  let lp = dot_p / F.scale;
  let kb = F.kbox;
  if (kb.z > kb.x && all(lp >= kb.xy) && all(lp <= kb.zw)) {
    let d = textureSampleLevel(knock_tex, knock_samp, (lp - kb.xy) / (kb.zw - kb.xy), 0.0).r * F.knock_range;
    alpha = alpha * smoothstep(F.knock_lo, F.knock_hi, d);
  }

  let radius = F.radius + 0.45 * F.scale * lens;
  let cov = clamp(radius - length(pos - dot_p) + 0.5, 0.0, 1.0);
  let a = clamp(alpha * F.fade * cov, 0.0, 1.0);
  return vec4f(INK * a, a);
}
