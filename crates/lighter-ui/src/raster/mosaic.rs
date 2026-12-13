//! Incremental reduction of packed cells into visible squares, shared with mosaic.wgsl.
use super::*;
use crate::layout::mosaic::{FillOrder, MosaicGeometry};
use crate::scene::{ACTIVITY_INK, ACTIVITY_MIN, activity_phase};
use std::f32::consts::TAU;

const QUEUED: [f32; 3] = [0.0667, 0.0667, 0.0706];
const HAIRLINE: [f32; 3] = [0.1490, 0.1490, 0.1569];

impl Raster {
    pub(super) fn mosaic_prepare(
        &mut self,
        md: &crate::scene::MosaicDraw,
        cells: &mut CellMirror,
        perm: (u64, &[u32]),
        g: &Globals,
        damage: &mut Vec<PxRect>,
        full: &mut bool,
    ) -> usize {
        let m = &mut self.mosaic;
        let total = md.total_squares as usize;
        // Keep the reduction across frames, including frames that only change the active shimmer.
        let all = m.words.len() != total
            || m.bands.len() != md.bands.len()
            || m.bands.iter().zip(&md.bands).any(|(a, b)| a.layout != b.layout || a.files != b.files)
            || m.perm_generation != Some(perm.0)
            || m.inverse.len() != perm.1.len();
        if m.perm_generation != Some(perm.0) || m.inverse.len() != perm.1.len() {
            m.perm_generation = Some(perm.0);
            m.inverse.clear();
            m.inverse.resize(perm.1.len(), u32::MAX);
            for (p, &c) in perm.1.iter().enumerate() {
                if (c as usize) < m.inverse.len() {
                    m.inverse[c as usize] = p as u32;
                }
            }
            *full = true;
        }
        let ranges = cells.take_dirty_ranges();
        if all || m.bands != md.bands || m.alpha != md.alpha || m.reduced != g.reduced {
            *full = true;
        }
        let time = if g.reduced { 0.0 } else { md.time };
        let moving = m.time != time;
        m.time = time;
        m.reduced = g.reduced;
        m.bands.clear();
        m.bands.extend_from_slice(&md.bands);
        m.alpha = md.alpha;
        m.words.resize(total, 0);
        m.mark.clear();
        m.mark.resize(total.div_ceil(64), 0);
        m.dirty_squares.clear();
        let cell_words: &[u32] = bytemuck::cast_slice(cells.cells());
        if all {
            m.animated.clear();
            m.dirty_squares.extend(0..total as u32);
        } else {
            for r in ranges {
                for c in r {
                    let p = if perm.1.is_empty() { c as u32 } else { m.inverse.get(c).copied().unwrap_or(u32::MAX) };
                    if p == u32::MAX {
                        continue;
                    }
                    let bi = m.bands.partition_point(|b| b.files[0] <= p).saturating_sub(1);
                    let b = &m.bands[bi];
                    if p < b.files[0] || p >= b.files[0] + b.files[1] {
                        continue;
                    }
                    let k = b.layout[3].max(1);
                    let s = b.layout[1] + (p - b.files[0]) / k;
                    if (s as usize) < total && m.mark[s as usize / 64] & (1 << (s % 64)) == 0 {
                        m.mark[s as usize / 64] |= 1 << (s % 64);
                        m.dirty_squares.push(s);
                    }
                }
            }
        }
        let active = |word: u32| (word >> 8) & 3 == 1;
        let n = m.dirty_squares.len();
        for i in 0..n {
            let s = m.dirty_squares[i];
            let bi = m.bands.partition_point(|b| b.layout[1] <= s).saturating_sub(1);
            let b = m.bands[bi];
            let word = reduce_square(&b, s, cell_words, perm.1);
            let old = m.words[s as usize];
            m.words[s as usize] = word;
            if active(word) && (all || !active(old)) {
                m.animated.push(s);
            }
            if !*full && word != old {
                damage.push(square_box(&b, s));
            }
        }
        // Only active squares shimmer. Completion pulses arrive through the dirty cell ranges.
        m.animated.retain(|&s| active(m.words[s as usize]));
        if moving && !*full {
            for &s in &m.animated {
                let i = m.bands.partition_point(|b| b.layout[1] <= s).saturating_sub(1);
                damage.push(square_box(&m.bands[i], s));
            }
        }
        n
    }
}

impl Painter<'_> {
    pub(super) fn mosaic_rect(&self, fb: &mut Rows<'_>, r: PxRect) {
        let m = self.mosaic;
        let g = &self.g;
        let seam = pack(HAIRLINE[0], HAIRLINE[1], HAIRLINE[2], 1.0);
        let diag = pack(0.1961, 0.1961, 0.2078, 1.0);
        let ink = pack(ACTIVITY_INK.r, ACTIVITY_INK.g, ACTIVITY_INK.b, 1.);
        for b in &m.bands {
            let [x0, y0, x1, y1] = b.clip.map(|v| (v - 0.5).ceil() as i32);
            let clip = PxRect::new(x0, y0, x1, y1).inter(&r);
            if clip.is_empty() {
                continue;
            }
            let grid = geometry(b);
            if grid.squares == 0 {
                continue;
            }
            let x = (clip.x0 - x0, clip.x1 - x0, x1 - x0);
            let y = (clip.y0 - y0, clip.y1 - y0, y1 - y0);
            let (major, minor) = if grid.order == FillOrder::RowMajor { (y, x) } else { (x, y) };
            let hair = (g.scale + 0.25).floor().max(1.0);
            let alpha = b.tint[3] * m.alpha;
            let a8 = (alpha.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
            for line in visible(major, grid.major) {
                let start = grid.start_rank(line);
                for slot in visible(minor, grid.slots(line)) {
                    let rank = start + slot;
                    let word = m.words[b.layout[1] as usize + rank as usize];
                    let cell = grid.bounds(rank);
                    // Queued cells paint the shared gutters. Others leave the canvas
                    // visible there. The last row and column always fill the band.
                    let queued = (word >> 8) & 3 == 0;
                    let right = cell.right() - if cell.right() < x1 { grid.gutter } else { 0 };
                    let bottom = cell.bottom() - if cell.bottom() < y1 { grid.gutter } else { 0 };
                    let (x0, y0) = (cell.x as f32, cell.y as f32);
                    let (w, h) = ((right - cell.x) as f32, (bottom - cell.y) as f32);
                    let sweep = ((word >> 8) & 3 == 1 && !g.reduced && w.min(h) >= ACTIVITY_MIN * g.scale)
                        .then(|| Activity::new(w, h, g.scale, activity_phase(m.time, b.layout[1] + rank)));
                    let (base, diagonal) = square_color(b, word, g, m.time, sweep.is_some());
                    let qx0 = cell.x.max(clip.x0);
                    let qy0 = cell.y.max(clip.y0);
                    let qx1 = clip.x1.min(if queued { cell.right() } else { right });
                    let qy1 = clip.y1.min(if queued { cell.bottom() } else { bottom });
                    if qx0 >= qx1 || qy0 >= qy1 {
                        continue;
                    }
                    for y in qy0..qy1 {
                        let out = fb.row(y as usize);
                        let py = y as f32 + 0.5;
                        let (w0, w1) = plain_window_span(g, y as u32);
                        let split = if y >= bottom { qx0 } else { right };
                        if !diagonal && sweep.is_none() && a8 == 255 && qx0 >= w0 as i32 && qx1 <= w1 as i32 {
                            let cut = split.clamp(qx0, qx1) as usize;
                            out[qx0 as usize..cut].fill(base);
                            out[cut..qx1 as usize].fill(seam);
                            continue;
                        }
                        for x in qx0..qx1 {
                            let px = x as f32 + 0.5;
                            let (lx, ly) = (px - x0, py - y0);
                            let mut c = if x < split { base } else { seam };
                            if let Some(sweep) = &sweep {
                                c = lerp_px(c, ink, unorm(sweep.coverage(lx, ly)));
                            } else if diagonal {
                                let d = (lx * h + ly * w - w * h).abs() / length(w, h);
                                let line = (0.5 + 0.5 * hair - d).clamp(0.0, 1.0);
                                if line > 0.0 {
                                    c = lerp_px(c, diag, (line * 255.0 + 0.5) as u32);
                                }
                            }
                            let inside = (x as u32) >= w0 && (x as u32) < w1;
                            let a = if inside { a8 } else { (alpha * window_mask(g, px, py) * 255.0 + 0.5) as u32 };
                            if a >= 255 {
                                out[x as usize] = c;
                            } else if a != 0 {
                                out[x as usize] = lerp_px(out[x as usize], c, a);
                            }
                        }
                    }
                }
            }
        }
    }
}
fn reduce_square(b: &MosaicBand, s: u32, cells: &[u32], perm: &[u32]) -> u32 {
    let rank = s - b.layout[1];
    let k = b.layout[3].max(1);
    let first = rank * k;
    let count = k.min(b.files[1] - first.min(b.files[1]));
    let identity = b.files[3] & 1 != 0;
    let (mut n_active, mut finished, mut errors, mut saved_sum, mut saved_n, mut pip, mut decay, mut hash) =
        (0u32, 0u32, 0u32, 0u32, 0u32, 0u32, 0u32, 0u32);
    for j in 0..count {
        let slot = (b.files[0] + first + j) as usize;
        let idx = if identity { slot } else { perm.get(slot).copied().unwrap_or(0) as usize };
        let c = cells.get(idx).copied().unwrap_or(0);
        let state = (c >> 8) & 3;
        let value = (c >> 11) & 255;
        if j == 0 {
            hash = (c >> 19) & 255;
        }
        pip |= (c >> 10) & 1;
        decay = decay.max((c >> 27) & 31);
        match state {
            1 => n_active += 1,
            2 => {
                finished += 1;
                saved_sum += value.min(100);
                saved_n += 1;
            }
            3 => {
                finished += 1;
                if value == 255 {
                    errors += 1;
                }
            }
            _ => {}
        }
    }
    let kind = if n_active > 0 {
        1
    } else if finished > 0 {
        if errors * 2 > finished { 3 } else { 2 }
    } else {
        0
    };
    let savings = if saved_n > 0 { saved_sum / saved_n } else { 255 };
    let frac = (finished * 255) / count.max(1);
    frac | (kind << 8) | (pip << 10) | (savings << 11) | (hash << 19) | (decay << 27)
}

/// Map the first and last pixel centres back through the rounded partition.
fn visible((first, end, extent): (i32, i32, i32), count: u32) -> std::ops::RangeInclusive<u32> {
    let index = |p: i32| (((2 * p as u64 + 1) * u64::from(count) - 1) / (2 * extent as u64)) as u32;
    index(first)..=index(end - 1)
}

fn geometry(b: &MosaicBand) -> MosaicGeometry {
    let minor = (b.layout[0] & 0x7fff_ffff).max(1);
    let squares = b.layout[2];
    let [x, y, right, bottom] = b.clip.map(|v| v as i32);
    MosaicGeometry {
        origin: (x, y),
        extent: (right - x, bottom - y),
        pitch: b.grid[2] as i32,
        cell: b.grid[3] as i32,
        gutter: (b.grid[2] - b.grid[3]) as i32,
        minor,
        major: squares.div_ceil(minor),
        k: b.layout[3],
        squares,
        order: if b.layout[0] >> 31 != 0 { FillOrder::RowMajor } else { FillOrder::ColumnMajor },
    }
}

fn square_box(b: &MosaicBand, s: u32) -> PxRect {
    let cell = geometry(b).bounds(s - b.layout[1]);
    PxRect::new(cell.x, cell.y, cell.right(), cell.bottom())
}

/// Match the vertex shader's flat colour and error diagonal.
fn square_color(b: &MosaicBand, s: u32, g: &Globals, time: f32, sweep: bool) -> (u32, bool) {
    let frac = (s & 255) as f32 / 255.0;
    let kind = (s >> 8) & 3;
    let savings = (s >> 11) & 255;
    let hash = ((s >> 19) & 255) as f32 / 255.0;
    let decay = if g.reduced { 0.0 } else { (s >> 27) as f32 / 31.0 };
    let rgb = match kind {
        1 if sweep => [0.9804 * 0.96; 3],
        1 => {
            let shimmer = if g.reduced { 1.0 } else { 0.91 + 0.09 * (time * 15.70796 + hash * TAU).sin() };
            [0.9804 * shimmer; 3]
        }
        2 => {
            let strength =
                if savings <= 100 { 1.5 * (0.62 + 0.55 * hash) * (1.0 + 0.22 * savings as f32 / 100.0) } else { 0.9 };
            [0, 1, 2].map(|i| mix(QUEUED[i], (b.tint[i] * strength).min(1.0), frac))
        }
        3 => [0, 1, 2].map(|i| mix(QUEUED[i], crate::theme::color::FAILED_CELL[i], frac)),
        _ => QUEUED,
    };
    let [r, g_channel, b_channel] = rgb.map(|c| c + 0.5 * decay);
    (pack(r, g_channel, b_channel, 1.0), kind == 3 && b.grid[3] >= 6.0 * g.scale)
}
