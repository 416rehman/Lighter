// SSIMULACRA2 (0-100, 100 = identical), ported from codec-images' quality.rs so the loupe can
// score a result the server did not (a video frame, a vector render). Streaming over rows: a
// few rows of each of the six scales are alive at a time. Runs in js/quality-worker.js, never
// on the page's thread.

const NUM_SCALES = 6;
const SIGNALS = 5;
const CHANNELS = 3;
const C2 = 0.0009;

/** Recursive Gaussian (σ 1.5) coefficients, as `gauss()` in quality.rs. */
const G = (() => {
  const SIGMA = 1.5;
  const radius = Math.round(3.2795 * SIGMA + 0.2546);
  const piDiv2r = Math.PI / (2 * radius);
  const omega = [piDiv2r, 3 * piDiv2r, 5 * piDiv2r];
  const p1 = 1 / Math.tan(0.5 * omega[0]);
  const p3 = -1 / Math.tan(0.5 * omega[1]);
  const p5 = 1 / Math.tan(0.5 * omega[2]);
  const r1 = (p1 * p1) / Math.sin(omega[0]);
  const r3 = (-p3 * p3) / Math.sin(omega[1]);
  const r5 = (p5 * p5) / Math.sin(omega[2]);
  const negHalfSigma2 = -0.5 * SIGMA * SIGMA;
  const rho = omega.map((w) => Math.exp(negHalfSigma2 * w * w) / radius);
  const d13 = p1 * r3 - r1 * p3;
  const d35 = p3 * r5 - r3 * p5;
  const d51 = p5 * r1 - r5 * p1;
  const zeta15 = d35 / d13;
  const zeta35 = d51 / d13;
  const a = invert3([
    [p1, p3, p5],
    [r1, r3, r5],
    [zeta15, zeta35, 1],
  ]);
  const gamma = [1, radius * radius - SIGMA * SIGMA, zeta15 * rho[0] + zeta35 * rho[1] + rho[2]];
  const beta = [0, 1, 2].map((i) => a[i][0] * gamma[0] + a[i][1] * gamma[1] + a[i][2] * gamma[2]);
  return {
    radius,
    n2: Float32Array.from([0, 1, 2], (i) => -beta[i] * Math.cos(omega[i] * (radius + 1))),
    d1: Float32Array.from([0, 1, 2], (i) => -2 * Math.cos(omega[i])),
  };
})();

function invert3(m) {
  const det = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1]) - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0]) + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
  const inv = 1 / det;
  return [
    [(m[1][1] * m[2][2] - m[1][2] * m[2][1]) * inv, (m[0][2] * m[2][1] - m[0][1] * m[2][2]) * inv, (m[0][1] * m[1][2] - m[0][2] * m[1][1]) * inv],
    [(m[1][2] * m[2][0] - m[1][0] * m[2][2]) * inv, (m[0][0] * m[2][2] - m[0][2] * m[2][0]) * inv, (m[0][2] * m[1][0] - m[0][0] * m[1][2]) * inv],
    [(m[1][0] * m[2][1] - m[1][1] * m[2][0]) * inv, (m[0][1] * m[2][0] - m[0][0] * m[2][1]) * inv, (m[0][0] * m[1][1] - m[0][1] * m[1][0]) * inv],
  ];
}

const LINEAR = (() => {
  const ALPHA = 1.0550107;
  const BETA = 0.0030412825;
  const lut = new Float32Array(256);
  for (let i = 0; i < 256; i += 1) {
    const x = i / 255;
    lut[i] = x < 12.92 * BETA ? x / 12.92 : ((x + (ALPHA - 1)) / ALPHA) ** 2.4;
  }
  return lut;
})();

function blurRow(input, output, at, w) {
  const n = G.radius;
  const { n2, d1 } = G;
  let p1 = 0;
  let p3 = 0;
  let p5 = 0;
  let q1 = 0;
  let q3 = 0;
  let q5 = 0;
  for (let i = -n + 1; i < w; i += 1) {
    const left = i - n - 1;
    const right = i + n - 1;
    const sum = (left >= 0 ? input[left] : 0) + (right < w ? input[right] : 0);
    const o1 = sum * n2[0] - d1[0] * p1 - q1;
    const o3 = sum * n2[1] - d1[1] * p3 - q3;
    const o5 = sum * n2[2] - d1[2] * p5 - q5;
    q1 = p1;
    q3 = p3;
    q5 = p5;
    p1 = o1;
    p3 = o3;
    p5 = o5;
    if (i >= 0) output[at + i] = o1 + o3 + o5;
  }
}

const M = [0.3, 1 - 0.078 - 0.3, 0.078, 0.23, 1 - 0.078 - 0.23, 0.078, 0.24342269, 0.20476745, 1 - 0.24342269 - 0.20476745];
const BIAS = 0.0037930734;
const NEG_BIAS_CBRT = -Math.cbrt(BIAS);

/** Linear RGB planes (r, g, b at `from`, w each) to positive XYB planes in `out`. */
function toPositiveXyb(rgb, from, out, w) {
  for (let x = 0; x < w; x += 1) {
    const r = rgb[from + x];
    const g = rgb[from + w + x];
    const b = rgb[from + 2 * w + x];
    const m0 = Math.cbrt(Math.max(0, M[0] * r + M[1] * g + M[2] * b + BIAS)) + NEG_BIAS_CBRT;
    const m1 = Math.cbrt(Math.max(0, M[3] * r + M[4] * g + M[5] * b + BIAS)) + NEG_BIAS_CBRT;
    const m2 = Math.cbrt(Math.max(0, M[6] * r + M[7] * g + M[8] * b + BIAS)) + NEG_BIAS_CBRT;
    const xx = 0.5 * (m0 - m1);
    const yy = 0.5 * (m0 + m1);
    out[x] = xx * 14 + 0.42;
    out[w + x] = yy + 0.01;
    out[2 * w + x] = m2 - yy + 0.55;
  }
}

class Scale {
  constructor(w, h, level) {
    const signals = CHANNELS * SIGNALS;
    this.w = w;
    this.h = h;
    this.ringLen = 2 * G.radius + 1;
    this.ringBlur = new Float32Array(this.ringLen * signals * w);
    this.ringRaw = new Float32Array(this.ringLen * CHANNELS * 2 * w);
    this.prev = new Float32Array(signals * 3 * w);
    this.prev2 = new Float32Array(signals * 3 * w);
    this.rowsIn = 0;
    this.nextStep = -G.radius + 1;
    this.ssim = new Float64Array(CHANNELS * 2);
    this.edge = new Float64Array(CHANNELS * 4);
    this.outRows = new Float32Array(signals * w);
    this.scratch = new Float32Array(w);
    this.xybA = new Float32Array(CHANNELS * w);
    this.xybB = new Float32Array(CHANNELS * w);
    this.pending = null;
    this.next = w >= 8 && h >= 8 && level + 1 < NUM_SCALES ? new Scale(Math.ceil(w / 2), Math.ceil(h / 2), level + 1) : null;
  }

  pushRow(rgb) {
    const w = this.w;
    if (this.next) {
      if (this.pending === null) this.pending = rgb.slice();
      else {
        this.#emitDownscaled(this.pending, rgb);
        this.pending = null;
      }
    }
    toPositiveXyb(rgb, 0, this.xybA, w);
    toPositiveXyb(rgb, 3 * w, this.xybB, w);
    const slot = this.rowsIn % this.ringLen;
    const signals = CHANNELS * SIGNALS;
    const blurBase = slot * signals * w;
    const rawBase = slot * CHANNELS * 2 * w;
    const s = this.scratch;
    for (let c = 0; c < CHANNELS; c += 1) {
      const a = this.xybA.subarray(c * w, (c + 1) * w);
      const b = this.xybB.subarray(c * w, (c + 1) * w);
      this.ringRaw.set(a, rawBase + c * 2 * w);
      this.ringRaw.set(b, rawBase + (c * 2 + 1) * w);
      const at = blurBase + c * SIGNALS * w;
      blurRow(a, this.ringBlur, at, w);
      blurRow(b, this.ringBlur, at + w, w);
      for (let x = 0; x < w; x += 1) s[x] = a[x] * a[x];
      blurRow(s, this.ringBlur, at + 2 * w, w);
      for (let x = 0; x < w; x += 1) s[x] = b[x] * b[x];
      blurRow(s, this.ringBlur, at + 3 * w, w);
      for (let x = 0; x < w; x += 1) s[x] = a[x] * b[x];
      blurRow(s, this.ringBlur, at + 4 * w, w);
    }
    this.rowsIn += 1;
    while (this.nextStep + G.radius - 1 < this.rowsIn) this.#verticalStep();
  }

  #emitDownscaled(even, odd) {
    const w = this.w;
    const ow = Math.ceil(w / 2);
    const row = new Float32Array(6 * ow);
    for (let plane = 0; plane < 6; plane += 1) {
      const base = plane * w;
      for (let ox = 0; ox < ow; ox += 1) {
        const x0 = base + 2 * ox;
        const x1 = base + Math.min(2 * ox + 1, w - 1);
        row[plane * ow + ox] = (even[x0] + even[x1] + odd[x0] + odd[x1]) * 0.25;
      }
    }
    this.next.pushRow(row);
  }

  #verticalStep() {
    const w = this.w;
    const radius = G.radius;
    const n = this.nextStep;
    const top = n - radius - 1;
    const bottom = n + radius - 1;
    const signals = CHANNELS * SIGNALS;
    const blur = this.ringBlur;
    for (let s = 0; s < signals; s += 1) {
      const topAt = top >= 0 ? (top % this.ringLen) * signals * w + s * w : -1;
      const bottomAt = bottom < this.h ? (bottom % this.ringLen) * signals * w + s * w : -1;
      const outAt = s * w;
      for (let k = 0; k < 3; k += 1) {
        const state = (s * 3 + k) * w;
        const n2 = G.n2[k];
        const d1 = G.d1[k];
        for (let x = 0; x < w; x += 1) {
          const t = topAt >= 0 ? blur[topAt + x] : 0;
          const b = bottomAt >= 0 ? blur[bottomAt + x] : 0;
          const o = (t + b) * n2 - d1 * this.prev[state + x] - this.prev2[state + x];
          this.prev2[state + x] = this.prev[state + x];
          this.prev[state + x] = o;
          if (k === 0) this.outRows[outAt + x] = o;
          else this.outRows[outAt + x] += o;
        }
      }
    }
    if (n >= 0) this.#accumulateRow(n);
    this.nextStep += 1;
  }

  #accumulateRow(y) {
    const w = this.w;
    const rawBase = (y % this.ringLen) * CHANNELS * 2 * w;
    const out = this.outRows;
    const raw = this.ringRaw;
    for (let c = 0; c < CHANNELS; c += 1) {
      const mu1 = (c * SIGNALS) * w;
      const mu2 = (c * SIGNALS + 1) * w;
      const s11 = (c * SIGNALS + 2) * w;
      const s22 = (c * SIGNALS + 3) * w;
      const s12 = (c * SIGNALS + 4) * w;
      const a = rawBase + c * 2 * w;
      const b = rawBase + (c * 2 + 1) * w;
      let dSum = 0;
      let d4Sum = 0;
      let e0 = 0;
      let e1 = 0;
      let e2 = 0;
      let e3 = 0;
      for (let x = 0; x < w; x += 1) {
        const m1 = out[mu1 + x];
        const m2 = out[mu2 + x];
        const muDiff = m1 - m2;
        const numM = 1 - muDiff * muDiff;
        const numS = 2 * (out[s12 + x] - m1 * m2) + C2;
        const denomS = out[s11 + x] - m1 * m1 + (out[s22 + x] - m2 * m2) + C2;
        const d = Math.max(0, 1 - (numM * numS) / denomS);
        dSum += d;
        const d2 = d * d;
        d4Sum += d2 * d2;
        const ratio = (1 + Math.abs(raw[b + x] - m2)) / (1 + Math.abs(raw[a + x] - m1)) - 1;
        const artifact = Math.max(0, ratio);
        const lost = Math.max(0, -ratio);
        e0 += artifact;
        e1 += artifact * artifact * (artifact * artifact);
        e2 += lost;
        e3 += lost * lost * (lost * lost);
      }
      this.ssim[c * 2] += dSum;
      this.ssim[c * 2 + 1] += d4Sum;
      this.edge[c * 4] += e0;
      this.edge[c * 4 + 1] += e1;
      this.edge[c * 4 + 2] += e2;
      this.edge[c * 4 + 3] += e3;
    }
  }

  finish(out) {
    while (this.nextStep < this.h) this.#verticalStep();
    if (this.pending !== null) {
      const even = this.pending;
      this.pending = null;
      this.#emitDownscaled(even, even);
    }
    const inv = 1 / (this.w * this.h);
    const avg = new Float64Array(18);
    for (let c = 0; c < CHANNELS; c += 1) {
      avg[c * 2] = this.ssim[c * 2] * inv;
      avg[c * 2 + 1] = Math.sqrt(Math.sqrt(this.ssim[c * 2 + 1] * inv));
      avg[6 + c * 4] = this.edge[c * 4] * inv;
      avg[6 + c * 4 + 1] = Math.sqrt(Math.sqrt(this.edge[c * 4 + 1] * inv));
      avg[6 + c * 4 + 2] = this.edge[c * 4 + 2] * inv;
      avg[6 + c * 4 + 3] = Math.sqrt(Math.sqrt(this.edge[c * 4 + 3] * inv));
    }
    out.push(avg);
    this.next?.finish(out);
  }
}

function scoreWithBackground(ref, dist, w, h, background) {
  const root = new Scale(w, h, 0);
  const row = new Float32Array(6 * w);
  for (let y = 0; y < h; y += 1) {
    for (const [img, base] of [
      [ref, 0],
      [dist, 3],
    ]) {
      const at = y * w * 4;
      for (let x = 0; x < w; x += 1) {
        const p = at + x * 4;
        const alpha = img[p + 3];
        for (let c = 0; c < 3; c += 1) {
          const lin = LINEAR[img[p + c]];
          row[(base + c) * w + x] = alpha === 255 ? lin : lin * (alpha / 255) + background * (1 - alpha / 255);
        }
      }
    }
    root.pushRow(row);
  }
  const scales = [];
  root.finish(scales);
  return combine(scales);
}

function combine(scales) {
  let ssim = 0;
  let i = 0;
  for (let c = 0; c < CHANNELS; c += 1) {
    for (const scale of scales) {
      for (let n = 0; n < 2; n += 1) {
        ssim += WEIGHT[i++] * Math.abs(scale[c * 2 + n]);
        ssim += WEIGHT[i++] * Math.abs(scale[6 + c * 4 + n]);
        ssim += WEIGHT[i++] * Math.abs(scale[6 + c * 4 + n + 2]);
      }
    }
  }
  ssim *= 0.9562382616834844;
  ssim = 6.248496625763138e-5 * ssim * ssim * ssim + (2.326765642916932 * ssim - 0.020884521182843837 * ssim * ssim);
  return ssim > 0 ? 100 - 10 * ssim ** 0.6276336467831387 : 100;
}

function padTo8(img, w, h) {
  const pw = Math.max(8, w);
  const ph = Math.max(8, h);
  const out = new Uint8ClampedArray(pw * ph * 4);
  for (let y = 0; y < ph; y += 1) {
    for (let x = 0; x < pw; x += 1) {
      const from = (Math.min(y, h - 1) * w + Math.min(x, w - 1)) * 4;
      out.set(img.subarray(from, from + 4), (y * pw + x) * 4);
    }
  }
  return out;
}

const hasAlpha = (img) => {
  for (let i = 3; i < img.length; i += 4) if (img[i] !== 255) return true;
  return false;
};

/**
 * SSIMULACRA2 of `distorted` against `reference`, both RGBA bytes of `width` × `height`: 100 for
 * identical images, 0 when the sizes differ. With alpha, the worse of a dark (0.1) and a light
 * (0.9) background, as on the server.
 */
export function ssimulacra2(reference, distorted, width, height) {
  if (reference.length !== width * height * 4 || distorted.length !== reference.length || width === 0 || height === 0) return 0;
  let same = true;
  for (let i = 0; i < reference.length && same; i += 1) same = reference[i] === distorted[i];
  if (same) return 100;
  let ref = reference;
  let dist = distorted;
  let w = width;
  let h = height;
  if (w < 8 || h < 8) {
    ref = padTo8(reference, width, height);
    dist = padTo8(distorted, width, height);
    w = Math.max(8, width);
    h = Math.max(8, height);
  }
  if (hasAlpha(ref) || hasAlpha(dist)) return Math.min(scoreWithBackground(ref, dist, w, h, 0.1), scoreWithBackground(ref, dist, w, h, 0.9));
  return scoreWithBackground(ref, dist, w, h, 0);
}

// prettier-ignore
const WEIGHT = [
  0.0, 0.0007376606707406586, 0.0, 0.0,
  0.0007793481682867309, 0.0, 0.0, 0.0004371155730107379,
  0.0, 1.1041726426657346, 0.00066284834129271, 0.00015231632783718752,
  0.0, 0.0016406437456599754, 0.0, 1.8422455520539298,
  11.441172603757666, 0.0, 0.0007989109436015163, 0.000176816438078653,
  0.0, 1.8787594979546387, 10.94906990605142, 0.0,
  0.0007289346991508072, 0.9677937080626833, 0.0, 0.00014003424285435884,
  0.9981766977854967, 0.00031949755934435053, 0.0004550992113792063, 0.0,
  0.0, 0.0013648766163243398, 0.0, 0.0,
  0.0, 0.0, 0.0, 7.466890328078848,
  0.0, 17.445833984131262, 0.0006235601634041466, 0.0,
  0.0, 6.683678146179332, 0.00037724407979611296, 1.027889937768264,
  225.20515300849274, 0.0, 0.0, 19.213238186143016,
  0.0011401524586618361, 0.001237755635509985, 176.39317598450694, 0.0,
  0.0, 24.43300999870476, 0.28520802612117757, 0.0004485436923833408,
  0.0, 0.0, 0.0, 34.77906344483772,
  44.835625328877896, 0.0, 0.0, 0.0,
  0.0, 0.0, 0.0, 0.0,
  0.0, 0.0008680556573291698, 0.0, 0.0,
  0.0, 0.0, 0.0, 0.0005313191874358747,
  0.0, 0.00016533814161379112, 0.0, 0.0,
  0.0, 0.0, 0.0, 0.0004179171803251336,
  0.0017290828234722833, 0.0, 0.0020827005846636437, 0.0,
  0.0, 8.826982764996862, 23.19243343998926, 0.0,
  95.1080498811086, 0.9863978034400682, 0.9834382792465353, 0.0012286405048278493,
  171.2667255897307, 0.9807858872435379, 0.0, 0.0,
  0.0, 0.0005130064588990679, 0.0, 0.00010854057858411537,
];
