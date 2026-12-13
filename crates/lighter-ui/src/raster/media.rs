//! Preview sampling, loupe resampling and the dot field for developing previews.
use super::*;

impl Painter<'_> {
    pub(super) fn color_image(&self, fb: &mut Rows<'_>, p: &Prim, q: [u32; 4]) {
        let Some(src) = &self.images[(p.flags & 1) as usize] else {
            return;
        };
        let (w, h) = (src.width as usize, src.height as usize);
        if w == 0 || h == 0 || src.rgba.len() / 4 / w < h {
            return;
        }
        let nearest = p.flags & 2 != 0;
        let tap = |pixel: u32, origin: f32, width: f32, count: usize| {
            let coord = (((pixel as f32 + 0.5 - origin) / width) * count as f32 - if nearest { 0.0 } else { 0.5 })
                .clamp(0.0, (count - 1) as f32);
            let index = coord as usize;
            (index, (index + 1).min(count - 1), if nearest { 0 } else { unorm(coord - index as f32) })
        };
        let cols: Vec<_> = (q[0]..q[2]).map(|x| tap(x, p.rect[0], p.rect[2], w)).collect();
        for y in q[1]..q[3] {
            let (y0, y1, v) = tap(y, p.rect[1], p.rect[3], h);
            let row = fb.row(y as usize);
            let (left, right) = plain_window_span(&self.g, y);
            for (x, &(x0, x1, u)) in (q[0]..q[2]).zip(&cols) {
                let read = |x: usize, y: usize| {
                    let i = (y * w + x) * 4;
                    u32::from_le_bytes([src.rgba[i + 2], src.rgba[i + 1], src.rgba[i], src.rgba[i + 3]])
                };
                let sample = if nearest {
                    read(x0, y0)
                } else {
                    lerp_px(lerp_px(read(x0, y0), read(x1, y0), u), lerp_px(read(x0, y1), read(x1, y1), u), v)
                };
                let inside = x >= left && x < right;
                let alpha = if inside && p.mask[0] >= 1.0 && p.color[3] == 1.0 {
                    sample >> 24
                } else {
                    self.a8(p, (sample >> 24) as f32 / 255.0, x as f32 + 0.5, y as f32 + 0.5, inside)
                };
                let pixel = &mut row[x as usize];
                *pixel = if alpha == 255 { sample } else { lerp_px(*pixel, sample | 0xff00_0000, alpha) };
            }
        }
    }
    pub(super) fn image(&self, fb: &mut Rows<'_>, p: &Prim, q: [u32; 4], d: &ImgDraw) {
        let e = &self.cont[d.entry];

        let opaque = p.color[3] >= 1.0 && p.mask[0] >= 1.0;
        for y in q[1]..q[3] {
            let yy = y as i32 - e.y0;
            if yy < 0 || yy as usize >= e.h {
                continue;
            }
            let src = &e.data[yy as usize * e.w..(yy as usize + 1) * e.w];
            let out = fb.row(y as usize);
            let (w0, w1) = plain_window_span(&self.g, y);
            let x0 = (q[0] as i32).max(e.x0) as u32;
            let x1 = (q[2] as i32).min(e.x0 + e.w as i32) as u32;
            if opaque {
                let (a0, a1) = (x0.max(w0), x1.min(w1).max(x0.max(w0)));
                for x in a0..a1 {
                    out[x as usize] = d.lut[src[(x as i32 - e.x0) as usize] as usize];
                }
                for x in (x0..a0.min(x1)).chain(a1.max(x0)..x1) {
                    let px = x as f32 + 0.5;
                    let a = self.a8(p, 1.0, px, y as f32 + 0.5, false);
                    if a != 0 {
                        out[x as usize] = lerp_px(out[x as usize], d.lut[src[(x as i32 - e.x0) as usize] as usize], a);
                    }
                }
            } else {
                for x in x0..x1 {
                    let px = x as f32 + 0.5;
                    let a = self.a8(p, 1.0, px, y as f32 + 0.5, x >= w0 && x < w1);
                    if a != 0 {
                        out[x as usize] = lerp_px(out[x as usize], d.lut[src[(x as i32 - e.x0) as usize] as usize], a);
                    }
                }
            }
        }
    }

    pub(super) fn develop(
        &self,
        fb: &mut Rows<'_>,
        p: &Prim,
        q: [u32; 4],
        t: &DevCells,
        img: Option<&ImgDraw>,
        s: &mut Scratch,
    ) {
        let oy = p.rect[1];
        let front = p.p0[0];
        let pitch = p.p0[2];
        let has_preview = p.flags & 2 != 0 && img.is_some();
        let front_y = p.rect[3] * (1.0 - front);
        let opaque = p.color[3] >= 1.0 && p.mask[0] >= 1.0;
        let line_w = (self.g.scale + 0.25).floor().max(1.0);
        // 0: grey dots only (all neighbour cells above the front); 1: general; 2: resolved.
        let class = |y: u32| -> u8 {
            let ly = y as f32 + 0.5 - oy;
            let resolve = if has_preview { smoothstep(pitch * 2.0, pitch * 7.0, ly - front_y) } else { 0.0 };
            let line = if front > 0.0 && front < 1.0 {
                (line_w * 0.5 + 0.5 - (ly - front_y).abs()).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let (w0, w1) = plain_window_span(&self.g, y);
            let plain = opaque && q[0] >= w0 && q[2] <= w1;
            if resolve >= 1.0 && line == 0.0 {
                2
            } else if plain && line == 0.0 && ly + 2.0 * pitch < front_y {
                0
            } else {
                1
            }
        };
        let mut y = q[1];
        while y < q[3] {
            let c = class(y);
            let mut y2 = y + 1;
            while y2 < q[3] && class(y2) == c {
                y2 += 1;
            }
            let part = [q[0], y, q[2], y2];
            match c {
                0 => self.develop_grey(fb, p, part, t, s),
                2 => self.image(fb, p, part, img.expect("resolved rows need a preview")),
                _ => self.develop_general(fb, p, part, t, img, s),
            }
            y = y2;
        }
    }

    /// The first cell of the 2 x 2 neighbourhood of the first and last column and row.
    fn blocks(p: &Prim, q: [u32; 4], s: &mut Scratch) {
        let pitch = p.p0[2];
        let blk = |l: f32| {
            let v = l / pitch;
            let b = v.floor();
            (b as i32) - i32::from(v - b < 0.5)
        };
        s.colblk.clear();
        s.colblk.extend([q[0], q[2] - 1].map(|x| blk(x as f32 + 0.5 - p.rect[0])));
        s.rowblk.clear();
        s.rowblk.extend([q[1], q[3] - 1].map(|y| blk(y as f32 + 0.5 - p.rect[1])));
    }

    /// Rows whose neighbour cells all sit above the front: one dot colour, so the shader's
    /// max-coverage rule is a max on packed pixels, written straight into the frame.
    fn develop_grey(&self, fb: &mut Rows<'_>, p: &Prim, q: [u32; 4], t: &DevCells, s: &mut Scratch) {
        let bg = self.grey_lut[0];
        for y in q[1]..q[3] {
            fb.row(y as usize)[q[0] as usize..q[2] as usize].fill(bg);
        }

        Self::blocks(p, q, s);
        let (ox, oy) = (p.rect[0], p.rect[1]);
        let pitch = p.p0[2];
        let (cmin, cmax) = (s.colblk[0], s.colblk[1] + 1);
        let (rmin, rmax) = (s.rowblk[0], s.rowblk[1] + 1);
        let lut = self.grey_lut;
        for j in rmin.max(t.j0)..=rmax.min(t.j0 + t.nj - 1) {
            // Pixel rows whose 2 x 2 neighbourhood includes cell row j: [(j - 1/2)p, (j + 3/2)p).
            let ry0 = ((oy + (j as f32 - 0.5) * pitch - 0.5).ceil() as i32).max(q[1] as i32);
            let ry1 = ((oy + (j as f32 + 1.5) * pitch - 0.5).ceil() as i32).min(q[3] as i32);
            if ry0 >= ry1 {
                continue;
            }
            for i in cmin.max(t.i0)..=cmax.min(t.i0 + t.ni - 1) {
                let ci = ((j - t.j0) * t.ni + (i - t.i0)) as usize;
                let (cx, cy, r, k) = (t.cx[ci], t.cy[ci], t.r[ci], t.k[ci]);
                if r <= -0.5 || k <= 0.0 {
                    continue;
                }
                let xa = ((ox + (i as f32 - 0.5) * pitch - 0.5).ceil() as i32).max(q[0] as i32);
                let xb = ((ox + (i as f32 + 1.5) * pitch - 0.5).ceil() as i32).min(q[2] as i32);
                if xa >= xb {
                    continue;
                }
                let (gx, gy) = (ox + cx, oy + cy);
                let ro = r + 0.5;
                let ri = r - 0.5;
                let full = lut[(k.min(1.0) * 255.0 + 0.5) as usize];
                let k255 = k.min(1.0) * 255.0;
                let y_lo = ((gy - ro - 0.5).floor() as i32).max(ry0);
                let y_hi = ((gy + ro + 0.5).ceil() as i32).min(ry1);
                for y in y_lo..y_hi {
                    let dy = y as f32 + 0.5 - gy;
                    let o2 = ro * ro - dy * dy;
                    if o2 <= 0.0 {
                        continue;
                    }
                    let ho = o2.sqrt();
                    let xs = ((gx - ho - 0.5).ceil() as i32).max(xa);
                    let xe = (((gx + ho - 0.5).floor() as i32) + 1).min(xb);
                    if xs >= xe {
                        continue;
                    }
                    let (mut is, mut ie) = (xs, xs);
                    if ri > 0.0 && dy * dy < ri * ri {
                        let hi = (ri * ri - dy * dy).sqrt();
                        is = ((gx - hi - 0.5).ceil() as i32).clamp(xs, xe);
                        ie = (((gx + hi - 0.5).floor() as i32) + 1).clamp(is, xe);
                    }
                    let row = fb.row(y as usize);
                    for x in (xs..is).chain(ie..xe) {
                        let dx = x as f32 + 0.5 - gx;
                        let cov = (r - (dx * dx + dy * dy).sqrt() + 0.5).clamp(0.0, 1.0);
                        let v = lut[(cov * k255 + 0.5) as usize];
                        let d = &mut row[x as usize];
                        *d = (*d).max(v);
                    }
                    for d in &mut row[is as usize..ie as usize] {
                        *d = (*d).max(full);
                    }
                }
            }
        }
    }

    fn develop_general(
        &self,
        fb: &mut Rows<'_>,
        p: &Prim,
        q: [u32; 4],
        t: &DevCells,
        img: Option<&ImgDraw>,
        s: &mut Scratch,
    ) {
        let (ox, oy) = (p.rect[0], p.rect[1]);
        let front = p.p0[0];
        let pitch = p.p0[2];
        let front_y = p.rect[3] * (1.0 - front);
        let (rw, rh) = ((q[2] - q[0]) as usize, (q[3] - q[1]) as usize);
        Self::blocks(p, q, s);
        s.a.clear();
        s.a.resize(rw * rh, 0);
        s.idx.clear();
        s.idx.resize(rw * rh, 0);
        let (cmin, cmax) = (s.colblk[0], s.colblk[1] + 1);
        let (rmin, rmax) = (s.rowblk[0], s.rowblk[1] + 1);
        for j in rmin.max(t.j0)..=rmax.min(t.j0 + t.nj - 1) {
            let ry0 = ((oy + (j as f32 - 0.5) * pitch - 0.5).ceil() as i32 - q[1] as i32).max(0);
            let ry1 = ((oy + (j as f32 + 1.5) * pitch - 0.5).ceil() as i32 - q[1] as i32).min(rh as i32);
            if ry0 >= ry1 {
                continue;
            }
            for i in cmin.max(t.i0)..=cmax.min(t.i0 + t.ni - 1) {
                let ci = ((j - t.j0) * t.ni + (i - t.i0)) as usize;
                let (cx, cy, r, k) = (t.cx[ci], t.cy[ci], t.r[ci], t.k[ci]);
                if r <= -0.5 || k <= 0.0 {
                    continue;
                }
                let rx0 = ((ox + (i as f32 - 0.5) * pitch - 0.5).ceil() as i32 - q[0] as i32).max(0);
                let rx1 = ((ox + (i as f32 + 1.5) * pitch - 0.5).ceil() as i32 - q[0] as i32).min(rw as i32);
                if rx0 >= rx1 {
                    continue;
                }
                let (gx, gy) = (ox + cx, oy + cy);
                let ro = r + 0.5;
                let ri = r - 0.5;
                let k255 = k.min(1.0) * 255.0;
                let full = (k255 + 0.5) as u8;
                let y_lo = ((gy - ro - 0.5).floor() as i32 - q[1] as i32).max(ry0);
                let y_hi = ((gy + ro + 0.5).ceil() as i32 - q[1] as i32).min(ry1);
                for yy in y_lo..y_hi {
                    let dy = (q[1] as i32 + yy) as f32 + 0.5 - gy;
                    let o2 = ro * ro - dy * dy;
                    if o2 <= 0.0 {
                        continue;
                    }
                    let ho = o2.sqrt();
                    let xs = ((gx - ho - 0.5).ceil() as i32 - q[0] as i32).max(rx0);
                    let xe = ((gx + ho - 0.5).floor() as i32 + 1 - q[0] as i32).min(rx1);
                    if xs >= xe {
                        continue;
                    }
                    let (mut is, mut ie) = (xs, xs);
                    if ri > 0.0 && dy * dy < ri * ri {
                        let hi = (ri * ri - dy * dy).sqrt();
                        is = ((gx - hi - 0.5).ceil() as i32 - q[0] as i32).clamp(xs, xe);
                        ie = ((gx + hi - 0.5).floor() as i32 + 1 - q[0] as i32).clamp(is, xe);
                    }
                    let base = yy as usize * rw;
                    for xx in (xs..is).chain(ie..xe) {
                        let dx = (q[0] as i32 + xx) as f32 + 0.5 - gx;
                        let cov = (r - (dx * dx + dy * dy).sqrt() + 0.5).clamp(0.0, 1.0);
                        let a = (cov * k255 + 0.5) as u8;
                        let o = base + xx as usize;
                        if a > s.a[o] {
                            s.a[o] = a;
                            s.idx[o] = ci as u32;
                        }
                    }
                    for o in base + is as usize..base + ie as usize {
                        if full > s.a[o] {
                            s.a[o] = full;
                            s.idx[o] = ci as u32;
                        }
                    }
                }
            }
        }

        let bg = self.grey_lut[0];
        let ink = pack(INK[0], INK[1], INK[2], 1.0);
        let line_w = (self.g.scale + 0.25).floor().max(1.0);
        let opaque = p.color[3] >= 1.0 && p.mask[0] >= 1.0;
        let cont = img.map(|d| (&self.cont[d.entry], &d.lut));
        for yy in 0..rh {
            let y = q[1] + yy as u32;
            let py = y as f32 + 0.5;
            let ly = py - oy;
            let resolve = if cont.is_some() { smoothstep(pitch * 2.0, pitch * 7.0, ly - front_y) } else { 0.0 };
            let line = if front > 0.0 && front < 1.0 {
                (line_w * 0.5 + 0.5 - (ly - front_y).abs()).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let r8 = (resolve * 255.0 + 0.5) as u32;
            let l8 = (line * 0.35 * 255.0 + 0.5) as u32;
            let crow = cont.and_then(|(e, lut)| {
                let cy = y as i32 - e.y0;
                (r8 > 0 && cy >= 0 && (cy as usize) < e.h)
                    .then(|| (&e.data[cy as usize * e.w..(cy as usize + 1) * e.w], e.x0, lut))
            });
            let (w0, w1) = plain_window_span(&self.g, y);
            let out = fb.row(y as usize);
            let base = yy * rw;
            for xx in 0..rw {
                let x = q[0] + xx as u32;
                let a = s.a[base + xx];
                let mut px = if a == 0 { bg } else { lerp_px(bg, t.col[s.idx[base + xx] as usize], u32::from(a)) };
                if let Some((row, x0, lut)) = crow {
                    let ci = (x as i32 - x0).clamp(0, row.len() as i32 - 1) as usize;
                    px = lerp_px(px, lut[row[ci] as usize], r8);
                }
                if l8 > 0 {
                    px = lerp_px(px, ink, l8);
                }
                if opaque && x >= w0 && x < w1 {
                    out[x as usize] = px;
                } else {
                    let al = self.a8(p, 1.0, x as f32 + 0.5, py, x >= w0 && x < w1);
                    if al != 0 {
                        out[x as usize] = lerp_px(out[x as usize], px, al);
                    }
                }
            }
        }
    }
}
/// Fills a cache entry with the ungraded 2 x 2 box of bilinear taps (prim.wgsl `preview_box`).
pub(super) fn fill_cont(e: &mut ContEntry, p: &Prim, preview: &[u8], psize: u32) {
    e.data.resize(e.w * e.h, 0);
    if psize == 0 {
        return;
    }
    let uv = p.p1;
    let size = (p.rect[2], p.rect[3]);
    let fx = (uv[2] - uv[0]).abs() / size.0.max(1.0);
    let fy = (uv[3] - uv[1]).abs() / size.1.max(1.0);
    let n = psize as i32;
    // Weights in 1/256: the two bilinear pairs each sum to 128.
    let taps = |lo: f32, hi: f32, pos: f32, off: f32| -> [(i32, u32); 4] {
        let mut t = [(0, 0); 4];
        for (k, sgn) in [-1.0f32, 1.0].iter().enumerate() {
            let v = (pos + sgn * off).clamp(lo, hi) - 0.5;
            let i0 = v.floor();
            let f = ((v - i0) * 128.0 + 0.5) as u32;
            let i0 = i0 as i32;
            t[2 * k] = (i0.clamp(0, n - 1), 128 - f);
            t[2 * k + 1] = ((i0 + 1).clamp(0, n - 1), f);
        }
        t
    };
    let (ulo, uhi) = (uv[0].min(uv[2]), uv[0].max(uv[2]));
    let (vlo, vhi) = (uv[1].min(uv[3]), uv[1].max(uv[3]));
    let cols: Vec<[(i32, u32); 4]> = (0..e.w)
        .map(|i| {
            let l = ((e.x0 as f32 + i as f32 + 0.5 - p.rect[0]) / size.0).clamp(0.0, 1.0);
            taps(ulo, uhi, mix(uv[0], uv[2], l), fx * 0.25)
        })
        .collect();
    let mut cache: Vec<(i32, Vec<u16>)> = Vec::new();
    let mut acc = vec![0u32; e.w];
    for yy in 0..e.h {
        let l = ((e.y0 as f32 + yy as f32 + 0.5 - p.rect[1]) / size.1).clamp(0.0, 1.0);
        let rows = taps(vlo, vhi, mix(uv[1], uv[3], l), fy * 0.25);
        acc.fill(0);
        for (ri, wy) in rows {
            if wy == 0 {
                continue;
            }
            let slot = match cache.iter().position(|c| c.0 == ri) {
                Some(s) => s,
                None => {
                    let src = &preview[ri as usize * n as usize..(ri as usize + 1) * n as usize];
                    let h: Vec<u16> = cols
                        .iter()
                        .map(|t| {
                            (u32::from(src[t[0].0 as usize]) * t[0].1
                                + u32::from(src[t[1].0 as usize]) * t[1].1
                                + u32::from(src[t[2].0 as usize]) * t[2].1
                                + u32::from(src[t[3].0 as usize]) * t[3].1) as u16
                        })
                        .collect();
                    if cache.len() >= 6 {
                        let oldest = cache.iter().enumerate().min_by_key(|c| c.1.0).map(|c| c.0).expect("cache");
                        cache[oldest] = (ri, h);
                        oldest
                    } else {
                        cache.push((ri, h));
                        cache.len() - 1
                    }
                }
            };
            for (a, v) in acc.iter_mut().zip(&cache[slot].1) {
                *a += u32::from(*v) * wy;
            }
        }
        for (o, a) in e.data[yy * e.w..(yy + 1) * e.w].iter_mut().zip(&acc) {
            *o = ((a + 32768) >> 16) as u8;
        }
    }
}

pub(super) fn develop_cells(p: &Prim, g: &Globals, preview: &[u8], psize: u32, rects: &[PxRect]) -> DevCells {
    let (ox, oy) = (p.rect[0], p.rect[1]);
    let size = (p.rect[2], p.rect[3]);
    let front = p.p0[0];
    let structure = p.p0[1];
    let pitch = p.p0[2];
    let seed = p.p0[3];
    let still = p.flags & 1 != 0;
    let has_preview = p.flags & 2 != 0 && psize > 0;
    let t = if still { 0.0 } else { g.time };
    let front_y = size.1 * (1.0 - front);
    let band_px = 6.0 * g.scale;
    let pb = prim_box(p, g);
    let mut need = PxRect::default();
    for r in rects {
        need = need.union(&r.inter(&pb));
    }
    let mut out = DevCells::default();
    if need.is_empty() {
        return out;
    }
    let i0 = ((need.x0 as f32 - ox) / pitch).floor() as i32 - 1;
    let i1 = ((need.x1 as f32 - ox) / pitch).floor() as i32 + 1;
    let j0 = ((need.y0 as f32 - oy) / pitch).floor() as i32 - 1;
    let j1 = ((need.y1 as f32 - oy) / pitch).floor() as i32 + 1;
    out.i0 = i0;
    out.j0 = j0;
    out.ni = i1 - i0 + 1;
    out.nj = j1 - j0 + 1;
    let n = (out.ni * out.nj) as usize;
    out.cx.reserve(n);
    out.cy.reserve(n);
    out.r.reserve(n);
    out.k.reserve(n);
    out.col.reserve(n);
    let ni = out.ni as usize;
    let (mut nx, mut ny, mut na) = (Vec::new(), Vec::new(), Vec::new());
    for j in j0..=j1 {
        let cj = j as f32;
        // vnoise along the row: the lattice hashes are shared by ~11 neighbouring cells.
        noise_row(0.09, seed, cj * 0.09 + t * 0.21, i0, ni, &mut nx);
        noise_row(0.09, t * 0.19, cj * 0.09 + seed + 11.0, i0, ni, &mut ny);
        noise_row(0.11, seed * 3.1 + t * 0.12, cj * 0.11 + t * 0.08, i0, ni, &mut na);
        for (k, i) in (i0..=i1).enumerate() {
            let ci = i as f32;
            let c =
                ((ci + 0.5) * pitch + (nx[k] - 0.5) * pitch * 0.3, (cj + 0.5) * pitch + (ny[k] - 0.5) * pitch * 0.3);
            let aura = na[k];
            let mut lum = aura * aura * 0.55;
            let mut img = 0.0;
            if has_preview {
                let u = mix(p.p1[0], p.p1[2], (c.0 / size.0).clamp(0.0, 1.0));
                let v = mix(p.p1[1], p.p1[3], (c.1 / size.1).clamp(0.0, 1.0));
                img = grade(bilinear(preview, psize, u, v), p.p2[0], p.p2[1], 0.0);
                let l = (img / (1.0 - p.p2[0]).max(0.2)).clamp(0.0, 1.0);
                lum = mix(lum, l, structure);
            }
            let below = ((c.1 - front_y) / (pitch * 5.0)).clamp(0.0, 1.0);
            let r = mix(lum.sqrt() * 0.48 * pitch, pitch * 0.75, below);
            let near = if c.1 < front_y && c.1 > front_y - band_px { 1.0 } else { 0.0 };
            let kk = (if c.1 >= front_y { 1.0 } else { 0.55 }) * (1.0 + 0.6 * near);
            out.cx.push(c.0);
            out.cy.push(c.1);
            out.r.push(r);
            out.k.push(kk);
            out.col.push(pack(
                mix(DEV_GREY[0], img, below),
                mix(DEV_GREY[1], img, below),
                mix(DEV_GREY[2], img, below),
                1.0,
            ));
        }
    }
    out
}

/// `vnoise(i * sx + ox, y)` for i in i0..i0+n, bit-identical, hashing each lattice column once.
fn noise_row(sx: f32, ox: f32, y: f32, i0: i32, n: usize, out: &mut Vec<f32>) {
    out.clear();
    let iy = y.floor();
    let fy = y - iy;
    let uy = fy * fy * (3.0 - 2.0 * fy);
    let mut last = f32::NAN;
    let (mut a, mut b, mut c, mut d) = (0.0, 0.0, 0.0, 0.0);
    for k in 0..n {
        let px = (i0 + k as i32) as f32 * sx + ox;
        let ix = px.floor();
        let fx = px - ix;
        if ix != last {
            last = ix;
            a = hash21(ix, iy);
            b = hash21(ix + 1.0, iy);
            c = hash21(ix, iy + 1.0);
            d = hash21(ix + 1.0, iy + 1.0);
        }
        let ux = fx * fx * (3.0 - 2.0 * fx);
        out.push(mix(mix(a, b, ux), mix(c, d, ux), uy));
    }
}

fn bilinear(atlas: &[u8], n: u32, u: f32, v: f32) -> f32 {
    if n == 0 {
        return 0.0;
    }
    let n = n as i32;
    let (tu, tv) = (u - 0.5, v - 0.5);
    let (x0, y0) = (tu.floor(), tv.floor());
    let (fx, fy) = (tu - x0, tv - y0);
    let t = |x: i32, y: i32| f32::from(atlas[(y.clamp(0, n - 1) * n + x.clamp(0, n - 1)) as usize]) / 255.0;
    let (x0, y0) = (x0 as i32, y0 as i32);
    mix(mix(t(x0, y0), t(x0 + 1, y0), fx), mix(t(x0, y0 + 1), t(x0 + 1, y0 + 1), fx), fy)
}

#[inline]
pub(super) fn grade(l: f32, veil: f32, curve: f32, pulse: f32) -> f32 {
    let v = mix(l, l * l * (3.0 - 2.0 * l), curve);
    (v * (1.0 - veil) * (1.0 + pulse)).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noise_row_matches_vnoise() {
        let mut out = Vec::new();
        for &(sx, ox, y) in &[(0.09f32, 17.3f32, 4.41f32), (0.11, 55.0, 0.3), (0.09, 1234.5, 99.9)] {
            noise_row(sx, ox, y, -3, 400, &mut out);
            for (k, v) in out.iter().enumerate() {
                let x = (-3 + k as i32) as f32 * sx + ox;
                assert_eq!(*v, vnoise(x, y));
            }
        }
    }
}
