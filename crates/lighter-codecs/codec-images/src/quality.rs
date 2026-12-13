//! SSIMULACRA2 perceptual metric and the quality search built on it.
//!
//! The metric follows libjxl's `tools/ssimulacra2.cc` (version 2.1): linear-RGB 2× pyramid over
//! six scales, XYB, recursive Gaussian blur (Charalampidis 2016, σ = 1.5), SSIM and edge maps,
//! 108 trained weights. This implementation streams rows through all six scales at once, so
//! memory stays at a few rows per scale regardless of image size (a 48 MP photo needs ~10 MB
//! instead of gigabytes), and nothing is allocated per pixel. The three XYB channels are
//! independent after colour conversion, so larger images score them on up to three threads.
//!
//! Images with transparency are scored on a dark and on a light background and the lower score
//! wins, so changes hidden in transparent areas never count while visible ones always do.

use std::borrow::Cow;
use std::ops::Range;
use std::sync::OnceLock;

use image::RgbaImage;
use lighter_plugin_sdk::CodecError;

const NUM_SCALES: usize = 6;
/// Signals blurred per channel: a, b, a², b², ab.
const SIGNALS: usize = 5;
const CHANNELS: usize = 3;
const C2: f32 = 0.0009;
/// Below this many pixels a score takes a few milliseconds and threads would only add overhead.
const PARALLEL_MIN_PIXELS: usize = 1 << 18;

/// SSIMULACRA2 of `distorted` against `reference`: 100 is identical, ≥ 90 is visually lossless,
/// ≥ 82 is perceptually lossless at normal viewing, 70 is high quality, 50 medium.
///
/// Images of different sizes score 0. Images smaller than 8×8 are edge-padded to 8×8.
pub fn ssimulacra2(reference: &RgbaImage, distorted: &RgbaImage) -> f32 {
    ssimulacra2_threads(reference, distorted, CHANNELS)
}

/// [`ssimulacra2`] on at most `threads` threads (the calling thread included), for jobs that
/// must stay within their CPU budget.
pub(crate) fn ssimulacra2_threads(reference: &RgbaImage, distorted: &RgbaImage, threads: usize) -> f32 {
    if reference.dimensions() != distorted.dimensions() {
        return 0.0;
    }
    if reference.as_raw() == distorted.as_raw() {
        return 100.0;
    }
    let (reference, distorted) = if reference.width() < 8 || reference.height() < 8 {
        (Cow::Owned(pad_to_8(reference)), Cow::Owned(pad_to_8(distorted)))
    } else {
        (Cow::Borrowed(reference), Cow::Borrowed(distorted))
    };
    let alpha = crate::raster::has_alpha(&reference) || crate::raster::has_alpha(&distorted);
    if alpha {
        let dark = score_with_background(&reference, &distorted, 0.1, threads);
        let light = score_with_background(&reference, &distorted, 0.9, threads);
        dark.min(light) as f32
    } else {
        score_with_background(&reference, &distorted, 0.0, threads) as f32
    }
}

fn pad_to_8(img: &RgbaImage) -> RgbaImage {
    let (w, h) = (img.width().max(8), img.height().max(8));
    RgbaImage::from_fn(w, h, |x, y| *img.get_pixel(x.min(img.width() - 1), y.min(img.height() - 1)))
}

/// Recursive Gaussian coefficients for σ = 1.5.
struct Gauss {
    radius: usize,
    n2: [f32; 3],
    d1: [f32; 3],
}

fn gauss() -> &'static Gauss {
    static G: OnceLock<Gauss> = OnceLock::new();
    G.get_or_init(|| {
        use std::f64::consts::PI;
        const SIGMA: f64 = 1.5;
        let radius = 3.2795f64.mul_add(SIGMA, 0.2546).round();
        let pi_div_2r = PI / (2.0 * radius);
        let omega = [pi_div_2r, 3.0 * pi_div_2r, 5.0 * pi_div_2r];
        let p1 = 1.0 / (0.5 * omega[0]).tan();
        let p3 = -1.0 / (0.5 * omega[1]).tan();
        let p5 = 1.0 / (0.5 * omega[2]).tan();
        let r1 = p1 * p1 / omega[0].sin();
        let r3 = -p3 * p3 / omega[1].sin();
        let r5 = p5 * p5 / omega[2].sin();
        let neg_half_sigma2 = -0.5 * SIGMA * SIGMA;
        let rho: Vec<f64> = omega.iter().map(|w| (neg_half_sigma2 * w * w).exp() / radius).collect();
        let d13 = p1.mul_add(r3, -r1 * p3);
        let d35 = p3.mul_add(r5, -r3 * p5);
        let d51 = p5.mul_add(r1, -r5 * p1);
        let zeta15 = d35 / d13;
        let zeta35 = d51 / d13;
        let a = invert3([[p1, p3, p5], [r1, r3, r5], [zeta15, zeta35, 1.0]]);
        let gamma = [1.0, radius.mul_add(radius, -SIGMA * SIGMA), zeta15.mul_add(rho[0], zeta35 * rho[1]) + rho[2]];
        let beta: Vec<f64> = (0..3).map(|i| a[i][0] * gamma[0] + a[i][1] * gamma[1] + a[i][2] * gamma[2]).collect();
        let mut n2 = [0f32; 3];
        let mut d1 = [0f32; 3];
        for i in 0..3 {
            n2[i] = (-beta[i] * (omega[i] * (radius + 1.0)).cos()) as f32;
            d1[i] = (-2.0 * omega[i].cos()) as f32;
        }
        Gauss { radius: radius as usize, n2, d1 }
    })
}

fn invert3(m: [[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let det = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1]) - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
    let inv = 1.0 / det;
    [
        [
            (m[1][1] * m[2][2] - m[1][2] * m[2][1]) * inv,
            (m[0][2] * m[2][1] - m[0][1] * m[2][2]) * inv,
            (m[0][1] * m[1][2] - m[0][2] * m[1][1]) * inv,
        ],
        [
            (m[1][2] * m[2][0] - m[1][0] * m[2][2]) * inv,
            (m[0][0] * m[2][2] - m[0][2] * m[2][0]) * inv,
            (m[0][2] * m[1][0] - m[0][0] * m[1][2]) * inv,
        ],
        [
            (m[1][0] * m[2][1] - m[1][1] * m[2][0]) * inv,
            (m[0][1] * m[2][0] - m[0][0] * m[2][1]) * inv,
            (m[0][0] * m[1][1] - m[0][1] * m[1][0]) * inv,
        ],
    ]
}

fn srgb_to_linear_lut() -> &'static [f32; 256] {
    static LUT: OnceLock<[f32; 256]> = OnceLock::new();
    LUT.get_or_init(|| {
        const ALPHA: f32 = 1.055_010_7;
        const BETA: f32 = 0.003_041_282_5;
        let mut lut = [0f32; 256];
        for (i, v) in lut.iter_mut().enumerate() {
            let x = i as f32 / 255.0;
            *v = if x < 12.92 * BETA { x / 12.92 } else { ((x + (ALPHA - 1.0)) / ALPHA).powf(2.4) };
        }
        lut
    })
}

/// One horizontal recursive-Gaussian pass over a row (zero outside the row).
fn blur_row(input: &[f32], output: &mut [f32], g: &Gauss) {
    let n = g.radius as isize;
    let w = input.len() as isize;
    let (mut p1, mut p3, mut p5) = (0f32, 0f32, 0f32);
    let (mut q1, mut q3, mut q5) = (0f32, 0f32, 0f32);
    let mut i = -n + 1;
    while i < w {
        let left = i - n - 1;
        let right = i + n - 1;
        let lv = if left >= 0 { input[left as usize] } else { 0.0 };
        let rv = if right < w { input[right as usize] } else { 0.0 };
        let sum = lv + rv;
        let o1 = sum * g.n2[0] - g.d1[0] * p1 - q1;
        let o3 = sum * g.n2[1] - g.d1[1] * p3 - q3;
        let o5 = sum * g.n2[2] - g.d1[2] * p5 - q5;
        q1 = p1;
        q3 = p3;
        q5 = p5;
        p1 = o1;
        p3 = o3;
        p5 = o5;
        if i >= 0 {
            output[i as usize] = o1 + o3 + o5;
        }
        i += 1;
    }
}

/// Per-scale accumulators.
#[derive(Default, Clone, Copy)]
struct ScaleSums {
    ssim: [[f64; 2]; CHANNELS],
    edge: [[f64; 4]; CHANNELS],
}

/// Streaming processor for one scale; owns the processor of the next coarser scale.
struct Scale {
    w: usize,
    h: usize,
    /// XYB channels this processor scores; the others are left at zero.
    channels: Range<usize>,
    ring_len: usize,
    /// Horizontally blurred signals per ring slot: [slot][channel*SIGNALS + s][x].
    ring_blur: Vec<f32>,
    /// Unblurred XYB rows per ring slot: [slot][channel*2 + (0 = a, 1 = b)][x].
    ring_raw: Vec<f32>,
    prev: Vec<f32>,
    prev2: Vec<f32>,
    rows_in: usize,
    next_step: isize,
    sums: ScaleSums,
    out_rows: Vec<f32>,
    scratch: Vec<f32>,
    xyb_a: Vec<f32>,
    xyb_b: Vec<f32>,
    /// Even row waiting for its partner before being downscaled: [a rgb, b rgb].
    pending: Option<Vec<f32>>,
    next: Option<Box<Scale>>,
}

impl Scale {
    /// Like libjxl, a scale is computed whenever the scale above it was at least 8×8, so the
    /// coarsest one may be smaller.
    fn new(w: usize, h: usize, level: usize, channels: Range<usize>) -> Option<Box<Scale>> {
        if level >= NUM_SCALES || w == 0 || h == 0 {
            return None;
        }
        let g = gauss();
        let ring_len = 2 * g.radius + 1;
        let signals = CHANNELS * SIGNALS;
        Some(Box::new(Scale {
            w,
            h,
            channels: channels.clone(),
            ring_len,
            ring_blur: vec![0.0; ring_len * signals * w],
            ring_raw: vec![0.0; ring_len * CHANNELS * 2 * w],
            prev: vec![0.0; signals * 3 * w],
            prev2: vec![0.0; signals * 3 * w],
            rows_in: 0,
            next_step: -(g.radius as isize) + 1,
            sums: ScaleSums::default(),
            out_rows: vec![0.0; signals * w],
            scratch: vec![0.0; w],
            xyb_a: vec![0.0; CHANNELS * w],
            xyb_b: vec![0.0; CHANNELS * w],
            pending: None,
            next: if w >= 8 && h >= 8 { Scale::new(w.div_ceil(2), h.div_ceil(2), level + 1, channels) } else { None },
        }))
    }

    /// Feeds one row of linear RGB: `rgb` holds [a_r, a_g, a_b, b_r, b_g, b_b] planes of width w.
    fn push_row(&mut self, rgb: &[f32]) {
        let w = self.w;
        if self.next.is_some() {
            match self.pending.take() {
                None => self.pending = Some(rgb.to_vec()),
                Some(even) => self.emit_downscaled(&even, rgb),
            }
        }
        to_positive_xyb(&rgb[..3 * w], &mut self.xyb_a, w);
        to_positive_xyb(&rgb[3 * w..], &mut self.xyb_b, w);

        let g = gauss();
        let slot = self.rows_in % self.ring_len;
        let signals = CHANNELS * SIGNALS;
        let blur_base = slot * signals * w;
        let raw_base = slot * CHANNELS * 2 * w;
        for c in self.channels.clone() {
            let a = &self.xyb_a[c * w..(c + 1) * w];
            let b = &self.xyb_b[c * w..(c + 1) * w];
            self.ring_raw[raw_base + c * 2 * w..raw_base + (c * 2 + 1) * w].copy_from_slice(a);
            self.ring_raw[raw_base + (c * 2 + 1) * w..raw_base + (c * 2 + 2) * w].copy_from_slice(b);
            for s in 0..SIGNALS {
                for x in 0..w {
                    self.scratch[x] = match s {
                        0 => a[x],
                        1 => b[x],
                        2 => a[x] * a[x],
                        3 => b[x] * b[x],
                        _ => a[x] * b[x],
                    };
                }
                let at = blur_base + (c * SIGNALS + s) * w;
                blur_row(&self.scratch, &mut self.ring_blur[at..at + w], g);
            }
        }
        self.rows_in += 1;
        while self.next_step + (g.radius as isize) - 1 < self.rows_in as isize {
            self.vertical_step();
        }
    }

    fn emit_downscaled(&mut self, even: &[f32], odd: &[f32]) {
        let w = self.w;
        let ow = w.div_ceil(2);
        let mut row = vec![0f32; 6 * ow];
        for plane in 0..6 {
            let e = &even[plane * w..(plane + 1) * w];
            let o = &odd[plane * w..(plane + 1) * w];
            let out = &mut row[plane * ow..(plane + 1) * ow];
            for (ox, v) in out.iter_mut().enumerate() {
                let x0 = 2 * ox;
                let x1 = (2 * ox + 1).min(w - 1);
                *v = (e[x0] + e[x1] + o[x0] + o[x1]) * 0.25;
            }
        }
        if let Some(next) = self.next.as_mut() {
            next.push_row(&row);
        }
    }

    fn vertical_step(&mut self) {
        let g = gauss();
        let (w, h) = (self.w, self.h);
        let radius = g.radius as isize;
        let n = self.next_step;
        let top = n - radius - 1;
        let bottom = n + radius - 1;
        let signals = CHANNELS * SIGNALS;
        for s in self.channels.start * SIGNALS..self.channels.end * SIGNALS {
            let top_at = (top >= 0).then(|| (top as usize % self.ring_len) * signals * w + s * w);
            let bottom_at = (bottom < h as isize).then(|| (bottom as usize % self.ring_len) * signals * w + s * w);
            let out = &mut self.out_rows[s * w..(s + 1) * w];
            for k in 0..3 {
                let state = (s * 3 + k) * w;
                let prev = &mut self.prev[state..state + w];
                let prev2 = &mut self.prev2[state..state + w];
                let (n2, d1) = (g.n2[k], g.d1[k]);
                for x in 0..w {
                    let t = top_at.map_or(0.0, |at| self.ring_blur[at + x]);
                    let b = bottom_at.map_or(0.0, |at| self.ring_blur[at + x]);
                    let o = (t + b) * n2 - d1 * prev[x] - prev2[x];
                    prev2[x] = prev[x];
                    prev[x] = o;
                    if k == 0 {
                        out[x] = o;
                    } else {
                        out[x] += o;
                    }
                }
            }
        }
        if n >= 0 {
            self.accumulate_row(n as usize);
        }
        self.next_step += 1;
    }

    fn accumulate_row(&mut self, y: usize) {
        let w = self.w;
        let raw_base = (y % self.ring_len) * CHANNELS * 2 * w;
        for c in self.channels.clone() {
            let m = |s: usize| &self.out_rows[(c * SIGNALS + s) * w..(c * SIGNALS + s + 1) * w];
            let (mu1, mu2, s11, s22, s12) = (m(0), m(1), m(2), m(3), m(4));
            let a = &self.ring_raw[raw_base + c * 2 * w..raw_base + (c * 2 + 1) * w];
            let b = &self.ring_raw[raw_base + (c * 2 + 1) * w..raw_base + (c * 2 + 2) * w];
            let (mut d_sum, mut d4_sum) = (0f64, 0f64);
            let mut e = [0f64; 4];
            for x in 0..w {
                let (m1, m2) = (mu1[x], mu2[x]);
                let mu_diff = m1 - m2;
                let num_m = mu_diff.mul_add(-mu_diff, 1.0);
                let num_s = 2f32.mul_add(s12[x] - m1 * m2, C2);
                let denom_s = (s11[x] - m1 * m1) + (s22[x] - m2 * m2) + C2;
                let d = (1.0 - f64::from((num_m * num_s) / denom_s)).max(0.0);
                d_sum += d;
                let d2 = d * d;
                d4_sum += d2 * d2;

                let d1 = (1.0 + f64::from((b[x] - m2).abs())) / (1.0 + f64::from((a[x] - m1).abs())) - 1.0;
                let artifact = d1.max(0.0);
                let lost = (-d1).max(0.0);
                e[0] += artifact;
                e[1] += (artifact * artifact) * (artifact * artifact);
                e[2] += lost;
                e[3] += (lost * lost) * (lost * lost);
            }
            self.sums.ssim[c][0] += d_sum;
            self.sums.ssim[c][1] += d4_sum;
            for (sum, v) in self.sums.edge[c].iter_mut().zip(e) {
                *sum += v;
            }
        }
    }

    /// Flushes remaining rows of this and coarser scales and returns their per-scale averages.
    fn finish(mut self: Box<Self>, out: &mut Vec<[f64; 18]>) {
        while self.next_step < self.h as isize {
            self.vertical_step();
        }
        if let Some(even) = self.pending.take() {
            let copy = even.clone();
            self.emit_downscaled(&even, &copy);
        }
        let inv = 1.0 / (self.w * self.h) as f64;
        let mut avg = [0f64; 18];
        for c in 0..CHANNELS {
            avg[c * 2] = self.sums.ssim[c][0] * inv;
            avg[c * 2 + 1] = (self.sums.ssim[c][1] * inv).sqrt().sqrt();
            avg[6 + c * 4] = self.sums.edge[c][0] * inv;
            avg[6 + c * 4 + 1] = (self.sums.edge[c][1] * inv).sqrt().sqrt();
            avg[6 + c * 4 + 2] = self.sums.edge[c][2] * inv;
            avg[6 + c * 4 + 3] = (self.sums.edge[c][3] * inv).sqrt().sqrt();
        }
        out.push(avg);
        if let Some(next) = self.next.take() {
            next.finish(out);
        }
    }
}

/// Linear RGB planes (3 × w) to XYB, shifted into the positive range the SSIM formula expects.
fn to_positive_xyb(rgb: &[f32], out: &mut [f32], w: usize) {
    const M: [f32; 9] = [
        0.30,
        1.0 - 0.078 - 0.30,
        0.078,
        0.23,
        1.0 - 0.078 - 0.23,
        0.078,
        0.243_422_69,
        0.204_767_45,
        1.0 - 0.243_422_69 - 0.204_767_45,
    ];
    const BIAS: f32 = 0.003_793_073_4;
    static NEG_BIAS_CBRT: OnceLock<f32> = OnceLock::new();
    let neg_bias_cbrt = *NEG_BIAS_CBRT.get_or_init(|| -BIAS.cbrt());
    let (r, rest) = rgb.split_at(w);
    let (g, b) = rest.split_at(w);
    let (ox, rest) = out.split_at_mut(w);
    let (oy, ob) = rest.split_at_mut(w);
    for x in 0..w {
        let m0 = M[0].mul_add(r[x], M[1].mul_add(g[x], M[2].mul_add(b[x], BIAS))).max(0.0).cbrt() + neg_bias_cbrt;
        let m1 = M[3].mul_add(r[x], M[4].mul_add(g[x], M[5].mul_add(b[x], BIAS))).max(0.0).cbrt() + neg_bias_cbrt;
        let m2 = M[6].mul_add(r[x], M[7].mul_add(g[x], M[8].mul_add(b[x], BIAS))).max(0.0).cbrt() + neg_bias_cbrt;
        let xx = 0.5 * (m0 - m1);
        let yy = 0.5 * (m0 + m1);
        ox[x] = xx.mul_add(14.0, 0.42);
        oy[x] = yy + 0.01;
        ob[x] = (m2 - yy) + 0.55;
    }
}

/// Scores two equally sized images (≥ 8×8) on up to `threads` threads. `background` is the
/// linear-light grey that transparent pixels are composited onto.
fn score_with_background(reference: &RgbaImage, distorted: &RgbaImage, background: f32, threads: usize) -> f64 {
    let (w, h) = (reference.width() as usize, reference.height() as usize);
    let parts = if w * h < PARALLEL_MIN_PIXELS { 1 } else { threads.clamp(1, CHANNELS) };
    let scales = if parts == 1 {
        channel_sums(reference, distorted, background, 0..CHANNELS)
    } else {
        // Contiguous channel ranges; the calling thread scores the last one.
        let ranges: Vec<Range<usize>> = (0..parts).map(|i| i * CHANNELS / parts..(i + 1) * CHANNELS / parts).collect();
        std::thread::scope(|scope| {
            let (last, spawned) = ranges.split_last().expect("at least two parts");
            let workers: Vec<_> = spawned
                .iter()
                .map(|r| {
                    let r = r.clone();
                    scope.spawn(move || channel_sums(reference, distorted, background, r))
                })
                .collect();
            let mut total = channel_sums(reference, distorted, background, last.clone());
            for worker in workers {
                let part = worker.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic));
                total.resize(part.len(), [0f64; 18]);
                for (t, p) in total.iter_mut().zip(&part) {
                    for (t, p) in t.iter_mut().zip(p) {
                        *t += p;
                    }
                }
            }
            total
        })
    };
    if scales.is_empty() {
        return 100.0;
    }
    combine(&scales)
}

/// Per-scale averages for `channels` (zero for the others).
fn channel_sums(
    reference: &RgbaImage,
    distorted: &RgbaImage,
    background: f32,
    channels: Range<usize>,
) -> Vec<[f64; 18]> {
    let (w, h) = (reference.width() as usize, reference.height() as usize);
    let Some(mut root) = Scale::new(w, h, 0, channels) else { return Vec::new() };
    let lut = srgb_to_linear_lut();
    let mut row = vec![0f32; 6 * w];
    let (ra, da) = (reference.as_raw(), distorted.as_raw());
    for y in 0..h {
        for (img, base) in [(ra, 0usize), (da, 3usize)] {
            let src = &img[y * w * 4..(y + 1) * w * 4];
            for x in 0..w {
                let p = &src[x * 4..x * 4 + 4];
                let alpha = f32::from(p[3]) / 255.0;
                for c in 0..3 {
                    let lin = lut[p[c] as usize];
                    row[(base + c) * w + x] = if p[3] == 255 { lin } else { lin * alpha + background * (1.0 - alpha) };
                }
            }
        }
        root.push_row(&row);
    }
    let mut scales = Vec::with_capacity(NUM_SCALES);
    root.finish(&mut scales);
    scales
}

fn combine(scales: &[[f64; 18]]) -> f64 {
    let mut ssim = 0.0f64;
    let mut i = 0usize;
    for c in 0..CHANNELS {
        for scale in scales {
            for n in 0..2 {
                ssim = WEIGHT[i].mul_add(scale[c * 2 + n].abs(), ssim);
                i += 1;
                ssim = WEIGHT[i].mul_add(scale[6 + c * 4 + n].abs(), ssim);
                i += 1;
                ssim = WEIGHT[i].mul_add(scale[6 + c * 4 + n + 2].abs(), ssim);
                i += 1;
            }
        }
    }
    ssim *= 0.956_238_261_683_484_4;
    ssim = (6.248_496_625_763_138e-5 * ssim * ssim)
        .mul_add(ssim, 2.326_765_642_916_932f64.mul_add(ssim, -0.020_884_521_182_843_837 * ssim * ssim));
    if ssim > 0.0 { ssim.powf(0.627_633_646_783_138_7).mul_add(-10.0, 100.0) } else { 100.0 }
}

/// Trained weights of SSIMULACRA2 2.1 (libjxl, BSD-3-Clause).
#[rustfmt::skip]
const WEIGHT: [f64; 108] = [
    0.0, 0.000_737_660_670_740_658_6, 0.0, 0.0,
    0.000_779_348_168_286_730_9, 0.0, 0.0, 0.000_437_115_573_010_737_9,
    0.0, 1.104_172_642_665_734_6, 0.000_662_848_341_292_71, 0.000_152_316_327_837_187_52,
    0.0, 0.001_640_643_745_659_975_4, 0.0, 1.842_245_552_053_929_8,
    11.441_172_603_757_666, 0.0, 0.000_798_910_943_601_516_3, 0.000_176_816_438_078_653,
    0.0, 1.878_759_497_954_638_7, 10.949_069_906_051_42, 0.0,
    0.000_728_934_699_150_807_2, 0.967_793_708_062_683_3, 0.0, 0.000_140_034_242_854_358_84,
    0.998_176_697_785_496_7, 0.000_319_497_559_344_350_53, 0.000_455_099_211_379_206_3, 0.0,
    0.0, 0.001_364_876_616_324_339_8, 0.0, 0.0,
    0.0, 0.0, 0.0, 7.466_890_328_078_848,
    0.0, 17.445_833_984_131_262, 0.000_623_560_163_404_146_6, 0.0,
    0.0, 6.683_678_146_179_332, 0.000_377_244_079_796_112_96, 1.027_889_937_768_264,
    225.205_153_008_492_74, 0.0, 0.0, 19.213_238_186_143_016,
    0.001_140_152_458_661_836_1, 0.001_237_755_635_509_985, 176.393_175_984_506_94, 0.0,
    0.0, 24.433_009_998_704_76, 0.285_208_026_121_177_57, 0.000_448_543_692_383_340_8,
    0.0, 0.0, 0.0, 34.779_063_444_837_72,
    44.835_625_328_877_896, 0.0, 0.0, 0.0,
    0.0, 0.0, 0.0, 0.0,
    0.0, 0.000_868_055_657_329_169_8, 0.0, 0.0,
    0.0, 0.0, 0.0, 0.000_531_319_187_435_874_7,
    0.0, 0.000_165_338_141_613_791_12, 0.0, 0.0,
    0.0, 0.0, 0.0, 0.000_417_917_180_325_133_6,
    0.001_729_082_823_472_283_3, 0.0, 0.002_082_700_584_663_643_7, 0.0,
    0.0, 8.826_982_764_996_862, 23.192_433_439_989_26, 0.0,
    95.108_049_881_108_6, 0.986_397_803_440_068_2, 0.983_438_279_246_535_3, 0.001_228_640_504_827_849_3,
    171.266_725_589_730_7, 0.980_785_887_243_537_9, 0.0, 0.0,
    0.0, 0.000_513_006_458_899_067_9, 0.0, 0.000_108_540_578_584_115_37,
];

/// One encode tried by [`search`].
#[cfg_attr(not(feature = "engine-native"), allow(dead_code))]
#[derive(Debug, Clone)]
pub(crate) struct Probe {
    pub quality: f32,
    pub data: Vec<u8>,
    pub score: f32,
}

/// Bounds of a quality search for one codec.
#[cfg_attr(not(feature = "engine-native"), allow(dead_code))]
#[derive(Debug, Clone, Copy)]
pub(crate) struct SearchPlan {
    /// Lowest and highest codec quality (0-100 scale) the search may try.
    pub min_q: f32,
    pub max_q: f32,
    /// First quality to try; a good guess saves encodes.
    pub start_q: f32,
    /// SSIMULACRA2 the output must reach.
    pub target: f32,
    /// If nothing reaches `target`, the best probe at or above `floor` is acceptable.
    pub floor: f32,
    /// Hard cap on encodes (at most five).
    pub max_encodes: usize,
}

/// Finds the smallest encode whose SSIMULACRA2 reaches the plan's target by bracketing and
/// interpolating on quality (score rises monotonically with quality for every engine here).
///
/// `encode` returns the probe for a quality; `on_probe` runs after each encode (progress,
/// cancellation). Returns `None` when no probe is acceptable.
#[cfg_attr(not(feature = "engine-native"), allow(dead_code))]
pub(crate) fn search(
    plan: &SearchPlan,
    mut encode: impl FnMut(f32) -> Result<Probe, CodecError>,
    mut on_probe: impl FnMut(usize) -> Result<(), CodecError>,
) -> Result<Option<Probe>, CodecError> {
    let mut best: Option<Probe> = None;
    let mut fallback: Option<Probe> = None;
    let mut pass: Option<(f32, f32)> = None;
    let mut fail: Option<(f32, f32)> = None;
    let mut q = plan.start_q.clamp(plan.min_q, plan.max_q).round();
    let mut tried: Vec<f32> = Vec::new();
    for i in 0..plan.max_encodes {
        tried.push(q);
        let probe = encode(q)?;
        on_probe(i)?;
        let score = probe.score;
        if score >= plan.target {
            pass = Some(match pass {
                Some(p) if p.0 <= q => p,
                _ => (q, score),
            });
            if best.as_ref().is_none_or(|b| probe.data.len() < b.data.len()) {
                best = Some(probe);
            }
        } else {
            fail = Some(match fail {
                Some(f) if f.0 >= q => f,
                _ => (q, score),
            });
            if score >= plan.floor && fallback.as_ref().is_none_or(|f| score > f.score) {
                fallback = Some(probe);
            }
        }
        let next = match (fail, pass) {
            (Some((fq, fs)), Some((pq, ps))) => {
                if pq - fq <= 1.0 {
                    break;
                }
                let t = if ps > fs { ((plan.target - fs) / (ps - fs)).clamp(0.15, 0.85) } else { 0.5 };
                (fq + t * (pq - fq)).round().clamp(fq + 1.0, pq - 1.0)
            }
            (None, Some((pq, ps))) => {
                if pq <= plan.min_q {
                    break;
                }
                (pq - step_for(ps - plan.target)).max(plan.min_q)
            }
            (Some((fq, fs)), None) => {
                if fq >= plan.max_q {
                    break;
                }
                (fq + step_for(plan.target - fs)).min(plan.max_q)
            }
            (None, None) => break,
        };
        if tried.contains(&next) {
            break;
        }
        q = next;
    }
    Ok(best.or(fallback))
}

/// Quality step for a score gap, assuming roughly half a point of score per quality unit.
#[cfg_attr(not(feature = "engine-native"), allow(dead_code))]
fn step_for(score_gap: f32) -> f32 {
    (score_gap.abs() * 2.0).clamp(4.0, 25.0).round()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn photo(w: u32, h: u32, seed: u32) -> RgbaImage {
        let mut state = seed.wrapping_mul(2_654_435_761).max(1);
        RgbaImage::from_fn(w, h, |x, y| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let noise = (state % 23) as i32 - 11;
            let base = |v: u32| v as i32 + noise;
            let r = base(x * 255 / w);
            let g = base(y * 255 / h);
            let b = base(if (x / 16 + y / 16) % 2 == 0 { 200 } else { 60 });
            image::Rgba([r.clamp(0, 255) as u8, g.clamp(0, 255) as u8, b.clamp(0, 255) as u8, 255])
        })
    }

    fn reference_crate(a: &RgbaImage, b: &RgbaImage) -> f64 {
        use ::ssimulacra2::{ColorPrimaries, Rgb, TransferCharacteristic, compute_frame_ssimulacra2};
        let conv = |img: &RgbaImage| {
            let data: Vec<[f32; 3]> = img
                .pixels()
                .map(|p| [f32::from(p.0[0]) / 255.0, f32::from(p.0[1]) / 255.0, f32::from(p.0[2]) / 255.0])
                .collect();
            Rgb::new(
                data,
                img.width() as usize,
                img.height() as usize,
                TransferCharacteristic::SRGB,
                ColorPrimaries::BT709,
            )
            .unwrap()
        };
        compute_frame_ssimulacra2(conv(a), conv(b)).unwrap()
    }

    #[test]
    fn matches_reference_implementation() {
        let a = photo(203, 157, 1);
        for (i, distortion) in [3i32, 9, 25].into_iter().enumerate() {
            let mut b = a.clone();
            let mut state = 77u32 + i as u32;
            for p in b.pixels_mut() {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                let d = (state >> 16) as i32 % (2 * distortion + 1) - distortion;
                for c in 0..3 {
                    p.0[c] = (i32::from(p.0[c]) + d).clamp(0, 255) as u8;
                }
            }
            let ours = f64::from(ssimulacra2(&a, &b));
            let theirs = reference_crate(&a, &b);
            assert!((ours - theirs).abs() < 0.05, "distortion {distortion}: ours {ours} vs reference {theirs}");
        }
    }

    #[test]
    fn threaded_channels_match_a_single_pass() {
        // 600 × 450 is above PARALLEL_MIN_PIXELS, so the scorer splits the channels.
        let a = photo(600, 450, 3);
        let b = photo(600, 450, 4);
        let one_pass = combine(&channel_sums(&a, &b, 0.0, 0..CHANNELS));
        for threads in [1, 2, 3, 16] {
            assert_eq!(score_with_background(&a, &b, 0.0, threads), one_pass, "{threads} threads");
        }
        assert_eq!(ssimulacra2_threads(&a, &b, 1), ssimulacra2(&a, &b));
    }

    #[test]
    fn identical_and_mismatched() {
        let a = photo(64, 48, 3);
        assert_eq!(ssimulacra2(&a, &a), 100.0);
        assert_eq!(ssimulacra2(&a, &photo(48, 64, 3)), 0.0);
        let tiny = photo(4, 3, 5);
        let mut tiny2 = tiny.clone();
        tiny2.put_pixel(0, 0, image::Rgba([0, 0, 0, 255]));
        let s = ssimulacra2(&tiny, &tiny2);
        assert!(s < 100.0 && s.is_finite());
    }

    #[test]
    fn transparency_hides_invisible_changes() {
        let mut a = photo(64, 64, 9);
        for p in a.pixels_mut() {
            p.0[3] = 0;
        }
        let mut b = a.clone();
        for p in b.pixels_mut() {
            p.0[0] = 255 - p.0[0];
        }
        assert!(ssimulacra2(&a, &b) > 99.0);
        let mut c = a.clone();
        c.pixels_mut().for_each(|p| p.0[3] = 255);
        assert!(ssimulacra2(&a, &c) < 60.0);
    }

    #[test]
    fn search_finds_threshold_with_few_encodes() {
        // Synthetic codec: score = quality - 5, size = quality * 10.
        let plan = SearchPlan { min_q: 30.0, max_q: 95.0, start_q: 75.0, target: 82.0, floor: 82.0, max_encodes: 5 };
        let mut calls = 0;
        let best = search(
            &plan,
            |q| {
                calls += 1;
                Ok(Probe { quality: q, data: vec![0; (q * 10.0) as usize], score: q - 5.0 })
            },
            |_| Ok(()),
        )
        .unwrap()
        .unwrap();
        assert!(calls <= 5);
        assert!(best.score >= 82.0);
        assert!(best.quality <= 89.0, "settled at {}", best.quality);
    }

    #[test]
    fn search_gives_up_cleanly() {
        let plan = SearchPlan { min_q: 30.0, max_q: 95.0, start_q: 75.0, target: 82.0, floor: 82.0, max_encodes: 5 };
        let r = search(&plan, |q| Ok(Probe { quality: q, data: vec![0; 10], score: 40.0 }), |_| Ok(())).unwrap();
        assert!(r.is_none());
        let cancelled =
            search(&plan, |q| Ok(Probe { quality: q, data: vec![], score: 90.0 }), |_| Err(CodecError::Cancelled));
        assert_eq!(cancelled.unwrap_err(), CodecError::Cancelled);
    }
}
