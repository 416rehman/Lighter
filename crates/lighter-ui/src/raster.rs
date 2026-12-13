//! CPU rasteriser for the live slab. Every renderer consumes the same scene and packed cells.
//! One retained premultiplied framebuffer is updated in disjoint row bands. Atlas uploads,
//! animation, primitive differences and dirty cell pages drive the damage map.

use crate::backend::Preview;
use crate::cells::CellMirror;
use crate::preview::PreviewUpload;
use crate::scene::LAYER_COUNT;
use crate::scene::{Layer, MosaicBand, Prim, Scene, WindowShape, kind};
use crate::text::{ATLAS_SIZE, GlyphUpload};
use crate::theme::color;
use rayon::prelude::*;
use std::sync::Arc;

mod damage;
mod media;
mod mosaic;
pub use damage::PxRect;
use damage::{animated_damage, cover_rect, diff_layer, prim_box};

/// A rasterised frame: `width × height` premultiplied `0xAARRGGBB` pixels, rows top down.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u32>,
}

const PIECE_W: i32 = 512;
const BAND_H: i32 = 32;
#[derive(Clone, Copy, Debug)]
struct Globals {
    scale: f32,
    time: f32,
    radius: f32,
    size: (f32, f32),
    size_px: (u32, u32),
    reduced: bool,
}

/// Per-frame statistics.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub damaged_px: i64,
    pub rects: usize,
    pub full: bool,
    pub cells: usize,
    pub squares: usize,
    pub cache_fill_px: usize,
}
/// Cell table of one DEVELOP primitive for this frame.
#[derive(Default)]
struct DevCells {
    i0: i32,
    j0: i32,
    ni: i32,
    nj: i32,
    cx: Vec<f32>,
    cy: Vec<f32>,
    r: Vec<f32>,
    k: Vec<f32>,
    col: Vec<u32>,
}

/// Ungraded 2 x 2-box preview samples of one IMAGE or DEVELOP prim (u8 luminance).
struct ContEntry {
    key: [u32; 11],
    x0: i32,
    y0: i32,
    w: usize,
    h: usize,
    data: Vec<u8>,
    used: bool,
}

struct ImgDraw {
    li: usize,
    pi: usize,
    entry: usize,
    lut: Box<[u32; 256]>,
}

#[derive(Default)]
struct MosaicCpu {
    perm_generation: Option<u64>,
    inverse: Vec<u32>,
    words: Vec<u32>,
    bands: Vec<MosaicBand>,
    animated: Vec<u32>,
    time: f32,
    reduced: bool,
    dirty_squares: Vec<u32>,
    mark: Vec<u64>,
    alpha: f32,
}

pub struct Raster {
    frame: Frame,
    rows_used: u32,
    fast_rects: bool,
    new_glyphs: bool,
    new_media: bool,
    images: [Option<Preview>; 2],
    pool: Option<rayon::ThreadPool>,
    threads: usize,
    atlas: Vec<u8>,
    preview: Vec<u8>,
    preview_size: u32,
    preview_gen: u32,
    prev: Vec<Vec<Prim>>,
    prev_key: Option<((u32, u32), u32, u32)>,
    mosaic: MosaicCpu,
    grid: Vec<bool>,
    cont: Vec<ContEntry>,
    grey_lut: Box<[u32; 256]>,
    pub stats: Stats,
}
fn shape_key(s: WindowShape) -> u32 {
    match s {
        WindowShape::Os => 0,
        WindowShape::Shader { radius } => 1 + (radius * 16.0) as u32,
    }
}

const DEV_BG: [f32; 3] = [0.0667, 0.0667, 0.0706];
const DEV_GREY: [f32; 3] = [0.957 * 0.42, 0.957 * 0.42, 0.961 * 0.42];
const INK: [f32; 3] = [0.957, 0.957, 0.961];

impl Default for Raster {
    fn default() -> Raster {
        Raster::new()
    }
}

impl Raster {
    pub fn new() -> Self {
        Self::with_threads(std::thread::available_parallelism().map_or(1, usize::from).min(6))
    }

    /// Helpers exist only after the first expensive paint. Small updates stay on the UI thread.
    pub fn with_threads(threads: usize) -> Self {
        let bg = pack(DEV_BG[0], DEV_BG[1], DEV_BG[2], 1.0);
        let grey = pack(DEV_GREY[0], DEV_GREY[1], DEV_GREY[2], 1.0);
        let mut grey_lut = Box::new([0u32; 256]);
        for (a, v) in grey_lut.iter_mut().enumerate() {
            *v = lerp_px(bg, grey, a as u32);
        }

        Self {
            frame: Frame::default(),
            fast_rects: true,
            rows_used: 0,
            new_glyphs: false,
            new_media: false,
            images: [None, None],
            pool: None,
            threads: threads.clamp(1, 8),
            atlas: vec![0; (ATLAS_SIZE * ATLAS_SIZE) as usize],
            preview: Vec::new(),
            preview_size: 0,
            preview_gen: 0,
            prev: vec![Vec::new(); LAYER_COUNT],
            prev_key: None,
            mosaic: MosaicCpu::default(),
            grid: Vec::new(),
            cont: Vec::new(),
            grey_lut,
            stats: Stats::default(),
        }
    }
    /// Copies glyph and knockout uploads into the CPU atlas.
    pub fn upload_glyphs(&mut self, uploads: &[GlyphUpload]) {
        self.new_glyphs |= !uploads.is_empty();
        let size = ATLAS_SIZE as usize;
        for u in uploads {
            let (x, y, w, h) = (u.x as usize, u.y as usize, u.w as usize, u.h as usize);
            if x + w > size || y + h > size || u.data.len() < w * h {
                tracing::warn!(x, y, w, h, "glyph upload outside the atlas");
                continue;
            }
            for row in 0..h {
                let dst = (y + row) * size + x;
                self.atlas[dst..dst + w].copy_from_slice(&u.data[row * w..(row + 1) * w]);
            }
            self.rows_used = self.rows_used.max(u.y + u.h);
        }
    }

    /// The atlas rows written so far, as one upload for the renderer that takes over (its
    /// atlas starts zeroed, like the rest of this one); empty if no glyph was drawn.
    pub fn into_atlas(self) -> Vec<GlyphUpload> {
        let h = self.rows_used;
        if h == 0 {
            return Vec::new();
        }
        let mut data = self.atlas;
        data.truncate((ATLAS_SIZE * h) as usize);
        vec![GlyphUpload { x: 0, y: 0, w: ATLAS_SIZE, h, data }]
    }

    pub fn atlas_uploads(&self) -> Vec<GlyphUpload> {
        let h = self.rows_used;
        if h == 0 {
            return vec![];
        }
        vec![GlyphUpload { x: 0, y: 0, w: ATLAS_SIZE, h, data: self.atlas[..(ATLAS_SIZE * h) as usize].to_vec() }]
    }

    /// Keep only the authoritative glyph atlas during GPU presentation.
    pub fn release_pixels(&mut self) {
        self.frame = Frame::default();
        self.preview = vec![];
        self.preview_size = 0;
        self.cont = vec![];
        self.images = [None, None];
        self.prev_key = None;
        self.mosaic = MosaicCpu::default();
        self.pool = None;
    }

    pub fn frame(&self) -> &Frame {
        &self.frame
    }

    /// Draw a standalone scene without session cells.
    pub fn draw(&mut self, scene: &Scene) -> Option<&Frame> {
        self.draw_session(scene, &mut CellMirror::new(), (0, &[]), false);
        Some(&self.frame)
    }
    pub fn upload_previews(&mut self, atlas_size: u32, uploads: &[PreviewUpload]) {
        if atlas_size != self.preview_size {
            self.preview_size = atlas_size;
            self.preview = vec![0; (atlas_size * atlas_size) as usize];
            self.new_media = true;
            self.preview_gen = self.preview_gen.wrapping_add(1);
        }
        let s = atlas_size as usize;
        for u in uploads {
            let (x, y, w, h) = (u.x as usize, u.y as usize, u.w as usize, u.h as usize);
            if x + w > s || y + h > s || u.data.len() < w * h {
                continue;
            }
            for row in 0..h {
                self.preview[(y + row) * s + x..(y + row) * s + x + w].copy_from_slice(&u.data[row * w..(row + 1) * w]);
            }
        }
        if !uploads.is_empty() {
            self.new_media = true;
            self.preview_gen = self.preview_gen.wrapping_add(1);
        }
    }

    /// Draws `scene`; returns the damaged rectangles (what a presenter would copy).
    pub fn draw_session(
        &mut self,
        scene: &Scene,
        cells: &mut CellMirror,
        perm: (u64, &[u32]),
        reduced: bool,
    ) -> Vec<PxRect> {
        let (w, h) = scene.size_px;
        let radius = match scene.shape {
            WindowShape::Os => 0.0,
            WindowShape::Shader { radius } => radius * scene.scale,
        };
        let g = Globals {
            scale: scene.scale,
            time: (f64::from(scene.time) % 3600.0) as f32,
            radius,
            size: (w as f32, h as f32),
            size_px: (w, h),
            reduced,
        };
        let key = ((w, h), scene.scale.to_bits(), shape_key(scene.shape));
        let mut stats = Stats::default();
        let mut full = false;
        let changed_images = scene.images.iter().zip(&self.images).any(|(a, b)| match (a, b) {
            (Some(a), Some(b)) => a.width != b.width || a.height != b.height || !Arc::ptr_eq(&a.rgba, &b.rgba),
            (None, None) => false,
            _ => true,
        });
        self.images.clone_from(&scene.images);
        let mut grow_rows: Option<(u32, u32)> = None;
        match self.prev_key {
            Some(((pw, ph), ps, psh)) if (pw, ph) != (w, h) => {
                // Same width, scale and shape with a new height (compartment growth): keep rows.
                if pw == w && ps == key.1 && psh == key.2 {
                    grow_rows = Some((ph, h));
                } else {
                    full = true;
                }
            }
            Some(k) if k == key => {}
            _ => full = true,
        }
        if self.frame.pixels.len() != (w * h) as usize {
            self.frame.pixels.resize((w * h) as usize, 0);
        }
        self.frame.width = w;
        self.frame.height = h;
        let frame = PxRect::new(0, 0, w as i32, h as i32);

        let mut damage: Vec<PxRect> = Vec::new();
        let mosaic_on =
            scene.mosaic.as_ref().is_some_and(|m| m.total_squares > 0 && !m.bands.is_empty() && m.alpha > 0.0);
        if mosaic_on {
            let md = scene.mosaic.as_ref().expect("mosaic");
            stats.squares = self.mosaic_prepare(md, cells, perm, &g, &mut damage, &mut full);
        } else {
            if !self.mosaic.bands.is_empty() {
                self.mosaic = MosaicCpu::default();
                full = true;
            }
            cells.take_dirty_ranges();
        }

        let mut cur: Vec<Vec<Prim>> = vec![Vec::new(); LAYER_COUNT];
        for (li, layer) in Layer::ORDER.iter().enumerate() {
            cur[li].extend_from_slice(scene.layer(*layer));
        }
        if !full {
            for (old, new) in self.prev.iter().zip(&cur) {
                diff_layer(old, new, &g, &mut damage);
            }
            for layer in &cur {
                for p in layer {
                    if (self.new_glyphs && matches!(p.kind, kind::GLYPH | kind::FIELD))
                        || (self.new_media && matches!(p.kind, kind::IMAGE | kind::DEVELOP))
                        || (changed_images && p.kind == kind::COLOR_IMAGE)
                    {
                        damage.push(prim_box(p, &g));
                    }
                    animated_damage(p, &g, &mut damage);
                }
            }
            if let Some((ph, nh)) = grow_rows {
                let (lo, hi) = (ph.min(nh) as i32, ph.max(nh) as i32);
                let r = (g.radius.ceil() as i32) + 3;
                damage.push(PxRect::new(0, lo - r, w as i32, hi + 1));
            }
        }
        self.prev = cur;
        self.prev_key = Some(key);

        self.new_glyphs = false;
        self.new_media = false;
        let rects = if full { vec![frame] } else { self.merge(&damage, frame) };
        stats.damaged_px = rects.iter().map(PxRect::area).sum();
        stats.rects = rects.len();
        stats.full = full || rects.as_slice() == [frame];
        if stats.damaged_px == 0 {
            self.stats = stats;
            return rects;
        }
        let costly =
            self.prev.iter().flatten().any(|p| matches!(p.kind, kind::IMAGE | kind::DEVELOP | kind::COLOR_IMAGE));
        let parallel = self.threads > 1 && stats.damaged_px >= if costly || mosaic_on { 160_000 } else { 1_500_000 };
        if parallel && self.pool.is_none() {
            self.pool = rayon::ThreadPoolBuilder::new()
                .num_threads(self.threads)
                .thread_name(|i| format!("lighter-paint-{i}"))
                .start_handler(|_| crate::platform::raise_ui_thread_priority())
                .build()
                .ok();
            if self.pool.is_none() {
                self.threads = 1;
            }
        }
        let pool = self.pool.as_ref().filter(|_| parallel);

        // Preview samples for IMAGE and DEVELOP prims under the damage (cached across frames).
        for e in &mut self.cont {
            e.used = false;
        }
        let mut imgs: Vec<ImgDraw> = Vec::new();
        let mut fills: Vec<usize> = Vec::new();
        for (li, layer) in self.prev.iter().enumerate() {
            for (pi, p) in layer.iter().enumerate() {
                let sampled = p.kind == kind::IMAGE || p.kind == kind::DEVELOP && p.flags & 2 != 0;
                if !sampled {
                    continue;
                }
                let dom =
                    PxRect::of_f(p.rect[0], p.rect[1], p.rect[0] + p.rect[2], p.rect[1] + p.rect[3]).inter(&frame);
                if dom.is_empty() {
                    continue;
                }
                let mut k = [0u32; 11];
                for i in 0..4 {
                    k[i] = p.rect[i].to_bits();
                    k[4 + i] = p.p1[i].to_bits();
                }
                k[8] = w;
                k[9] = h;
                k[10] = self.preview_gen;
                let cached = self.cont.iter().position(|e| e.key == k);
                if !rects.iter().any(|r| !prim_box(p, &g).inter(r).is_empty()) {
                    if let Some(i) = cached {
                        self.cont[i].used = true;
                    }
                    continue;
                }
                let entry = match cached {
                    Some(i) => i,
                    None => {
                        self.cont.push(ContEntry {
                            key: k,
                            x0: dom.x0,
                            y0: dom.y0,
                            w: (dom.x1 - dom.x0) as usize,
                            h: (dom.y1 - dom.y0) as usize,
                            data: Vec::new(),
                            used: true,
                        });
                        fills.push(self.cont.len() - 1);
                        stats.cache_fill_px += dom.area() as usize;
                        self.cont.len() - 1
                    }
                };
                self.cont[entry].used = true;
                let (veil, curve, pulse) =
                    if p.kind == kind::IMAGE { (p.p0[0], p.p0[1], p.p0[2]) } else { (p.p2[0], p.p2[1], p.p2[2]) };
                let mut lut = Box::new([0u32; 256]);
                for (i, v) in lut.iter_mut().enumerate() {
                    let c = unorm(media::grade(i as f32 / 255.0, veil, curve, pulse));
                    *v = 0xFF00_0000 | (c << 16) | (c << 8) | c;
                }
                imgs.push(ImgDraw { li, pi, entry, lut });
            }
        }
        let fill = |(index, entry): (usize, &mut ContEntry)| {
            if fills.binary_search(&index).is_ok() {
                let image = imgs.iter().find(|i| i.entry == index).expect("cache entry has a primitive");
                media::fill_cont(entry, &self.prev[image.li][image.pi], &self.preview, self.preview_size);
            }
        };
        if let Some(pool) = pool {
            pool.install(|| self.cont.par_iter_mut().enumerate().for_each(fill));
        } else {
            self.cont.iter_mut().enumerate().for_each(fill);
        }
        let develop = |(li, pi): (usize, usize)| {
            let cells = media::develop_cells(&self.prev[li][pi], &g, &self.preview, self.preview_size, &rects);
            (li, pi, cells)
        };
        // Develop cell tables for the damaged develop prims.
        let mut dev_list: Vec<(usize, usize)> = Vec::new();
        for (li, layer) in self.prev.iter().enumerate() {
            for (pi, p) in layer.iter().enumerate() {
                if p.kind == kind::DEVELOP && rects.iter().any(|r| !prim_box(p, &g).inter(r).is_empty()) {
                    dev_list.push((li, pi));
                }
            }
        }

        let dev: Vec<_> = if let Some(pool) = pool {
            pool.install(|| dev_list.into_par_iter().map(develop).collect())
        } else {
            dev_list.into_iter().map(develop).collect()
        };
        stats.cells = dev.iter().map(|(_, _, d)| d.cx.len()).sum();
        let boxes: Vec<Vec<PxRect>> = self.prev.iter().map(|l| l.iter().map(|p| prim_box(p, &g)).collect()).collect();
        let covers: Vec<Option<PxRect>> = self.prev[0].iter().map(|p| cover_rect(p, &g)).collect();
        let ctx = Painter {
            boxes: &boxes,
            covers: &covers,

            g,
            atlas: &self.atlas,
            layers: &self.prev,
            mosaic: &self.mosaic,
            mosaic_on,
            dev: &dev,
            imgs: &imgs,
            cont: &self.cont,
            grey_lut: &self.grey_lut,

            images: &self.images,
            fast_rects: self.fast_rects,
        };
        let band_len = w as usize * BAND_H as usize;
        let paint = |(i, pixels): (usize, &mut [u32])| {
            let first = i * BAND_H as usize;
            let mut chunk = Rows { first, width: w as usize, pixels };
            let mut scratch = Scratch::default();
            let extent = PxRect::new(0, first as i32, w as i32, first as i32 + BAND_H);
            for rect in &rects {
                let r = rect.inter(&extent);
                if !r.is_empty() {
                    let mut x = r.x0;
                    while x < r.x1 {
                        let end = (x + PIECE_W).min(r.x1);
                        ctx.draw_piece(&mut chunk, PxRect::new(x, r.y0, end, r.y1), &mut scratch);
                        x = end;
                    }
                }
            }
        };
        if let Some(pool) = pool {
            pool.install(|| self.frame.pixels.par_chunks_mut(band_len).enumerate().for_each(paint));
        } else {
            self.frame.pixels.chunks_mut(band_len).enumerate().for_each(paint);
        }
        self.cont.retain(|e| e.used);
        self.stats = stats;
        rects
    }
}

/// A disjoint slice of the framebuffer, indexed with absolute pixel coordinates.
struct Rows<'a> {
    first: usize,
    width: usize,
    pixels: &'a mut [u32],
}
impl Rows<'_> {
    fn row(&mut self, y: usize) -> &mut [u32] {
        let start = (y - self.first) * self.width;
        &mut self.pixels[start..start + self.width]
    }
}
#[derive(Default)]
struct Scratch {
    a: Vec<u8>,
    idx: Vec<u32>,
    colblk: Vec<i32>,
    rowblk: Vec<i32>,
}

struct Painter<'a> {
    boxes: &'a [Vec<PxRect>],
    covers: &'a [Option<PxRect>],

    g: Globals,
    atlas: &'a [u8],
    layers: &'a [Vec<Prim>],
    mosaic: &'a MosaicCpu,
    mosaic_on: bool,
    dev: &'a [(usize, usize, DevCells)],
    imgs: &'a [ImgDraw],
    cont: &'a [ContEntry],
    grey_lut: &'a [u32; 256],

    images: &'a [Option<Preview>; 2],
    fast_rects: bool,
}
impl Painter<'_> {
    /// Splits the piece at the edges of opaque Surface prims so each part can skip whatever an
    /// opaque prim hides, then draws the parts.
    fn draw_piece(&self, fb: &mut Rows<'_>, r: PxRect, s: &mut Scratch) {
        let mut xs = vec![r.x0, r.x1];
        let mut ys = vec![r.y0, r.y1];
        for c in self.covers.iter().flatten() {
            let i = c.inter(&r);
            if i.is_empty() {
                continue;
            }
            xs.extend([i.x0, i.x1]);
            ys.extend([i.y0, i.y1]);
        }
        xs.sort_unstable();
        xs.dedup();
        ys.sort_unstable();
        ys.dedup();
        for yw in ys.windows(2) {
            for xw in xs.windows(2) {
                self.draw_part(fb, PxRect::new(xw[0], yw[0], xw[1], yw[1]), s);
            }
        }
    }

    fn draw_part(&self, fb: &mut Rows<'_>, r: PxRect, s: &mut Scratch) {
        let surface = &self.layers[0];
        let mut start = None;
        for (i, c) in self.covers.iter().enumerate().rev() {
            if c.is_some_and(|c| c.inter(&r) == r) {
                start = Some(i);
                break;
            }
        }
        if start.is_none() {
            let base = color::CANVAS_BASE;
            let clear = if self.g.radius > 0.0 { 0 } else { pack(base.r, base.g, base.b, 1.0) };
            for y in r.y0..r.y1 {
                let row = fb.row(y as usize);
                row[r.x0 as usize..r.x1 as usize].fill(clear);
            }
        }
        for (pi, p) in surface.iter().enumerate().skip(start.unwrap_or(0)) {
            if !self.boxes[0][pi].inter(&r).is_empty() {
                self.prim(fb, p, 0, pi, r, s);
            }
        }
        if self.mosaic_on {
            self.mosaic_rect(fb, r);
        }
        for li in 1..LAYER_COUNT {
            for (pi, p) in self.layers[li].iter().enumerate() {
                if !self.boxes[li][pi].inter(&r).is_empty() {
                    self.prim(fb, p, li, pi, r, s);
                }
            }
        }
    }

    fn prim(&self, fb: &mut Rows<'_>, p: &Prim, li: usize, pi: usize, r: PxRect, s: &mut Scratch) {
        let Some(q) = quad(p, self.g.size_px, &r) else { return };
        let g = &self.g;
        match p.kind {
            kind::RECT => self.rect(fb, p, g, q),
            kind::FIELD => self.field(fb, p, g, q),
            kind::CIRCLE => self.shade(fb, p, g, q, |x, y| circle_coverage(p, x, y)),
            kind::LINE => self.shade(fb, p, g, q, |x, y| line_coverage(p, x, y)),
            kind::SHADOW => self.shade(fb, p, g, q, |x, y| shadow_coverage(p, x, y)),
            kind::GEAR => self.shade(fb, p, g, q, |x, y| gear_coverage(p, x, y)),
            kind::ACTIVITY => self.activity(fb, p, q),
            kind::DOT_GRID => self.shade(fb, p, g, q, |x, y| dot_grid_coverage(p, x, y)),
            kind::GLYPH => self.shade(fb, p, g, q, |x, y| glyph_coverage(self.atlas, p, x, y)),
            kind::COLOR_IMAGE => self.color_image(fb, p, q),
            kind::IMAGE => {
                if let Some(d) = self.imgs.iter().find(|d| d.li == li && d.pi == pi) {
                    self.image(fb, p, q, d);
                }
            }
            kind::DEVELOP => {
                if let Some((_, _, t)) = self.dev.iter().find(|(l, i, _)| *l == li && *i == pi) {
                    let img = self.imgs.iter().find(|d| d.li == li && d.pi == pi);
                    self.develop(fb, p, q, t, img, s);
                }
            }
            _ => {}
        }
    }
    /// Coverage alpha as 0..=255 including the prim's alpha, develop mask and window mask.
    #[inline]
    fn a8(&self, p: &Prim, cov: f32, px: f32, py: f32, inside: bool) -> u32 {
        let mut a = p.color[3] * cov;
        if a <= 0.0 {
            return 0;
        }
        if p.mask[0] < 1.0 {
            a *= develop_mask(&p.mask, px, py);
        }
        if !inside {
            a *= window_mask(&self.g, px, py);
        }
        (a.min(1.0) * 255.0 + 0.5) as u32
    }

    fn activity(&self, fb: &mut Rows<'_>, p: &Prim, q: [u32; 4]) {
        let [left, top, w, h] = p.rect;
        let sweep = Activity::new(w, h, self.g.scale, p.p0[0]);
        let ink = pack(p.color[0], p.color[1], p.color[2], 1.0);
        for y in q[1]..q[3] {
            let py = y as f32 + 0.5;
            let row = fb.row(y as usize);
            let (a, b) = plain_window_span(&self.g, y);
            for x in q[0]..q[2] {
                let px = x as f32 + 0.5;
                let coverage = sweep.coverage(px - left, py - top);
                let alpha = self.a8(p, coverage, px, py, x >= a && x < b);
                if alpha > 0 {
                    row[x as usize] = lerp_px(row[x as usize], ink, alpha);
                }
            }
        }
    }

    /// The shader path: `coverage` at every pixel centre of the quad.
    fn shade(&self, fb: &mut Rows<'_>, p: &Prim, g: &Globals, q: [u32; 4], coverage: impl Fn(f32, f32) -> f32) {
        let rgb = [p.color[0], p.color[1], p.color[2]];
        for y in q[1]..q[3] {
            let py = y as f32 + 0.5;
            let row = fb.row(y as usize);
            for x in q[0]..q[2] {
                let px = x as f32 + 0.5;
                let a = p.color[3] * coverage(px, py) * develop_mask(&p.mask, px, py) * window_mask(g, px, py);
                if a != 0.0 {
                    row[x as usize] = blend(row[x as usize], rgb, a);
                }
            }
        }
    }

    /// Rects: the shader path around the edge, a flat fill (or nothing, inside a stroke) where
    /// the shader's coverage is exactly 1 (or exactly 0).
    fn rect(&self, fb: &mut Rows<'_>, p: &Prim, g: &Globals, q: [u32; 4]) {
        let half = (p.rect[2] * 0.5, p.rect[3] * 0.5);
        let center = (p.rect[0] + half.0, p.rect[1] + half.1);
        let radius = p.p0[0].min(half.0.min(half.1));
        let stroke = p.p0[1];
        // Inside |pos − centre| ≤ half − inset the distance is max(|dx| − hx, |dy| − hy) ≤ −inset,
        // so the fill clamps to 1 and a stroke's inner edge cancels it. 1/64 px keeps rounding
        // at the boundary on the shader path.
        let inset = if stroke > 0.0 { radius.max(0.5 + stroke) } else { radius.max(0.5) } + 1.0 / 64.0;
        let span = |c: f32, h: f32| ((c - h + inset - 0.5).ceil(), (c + h - inset - 0.5).floor() + 1.0);
        let (ix0, ix1) = span(center.0, half.0);
        let (iy0, iy1) = span(center.1, half.1);
        let plain = self.fast_rects && p.mask[0] >= 1.0 && ix0 < ix1 && iy0 < iy1;
        let rgb = [p.color[0], p.color[1], p.color[2]];
        let a = p.color[3];

        let mut memo = (u32::MAX, blend(u32::MAX, rgb, a));
        for y in q[1]..q[3] {
            let (mut f0, mut f1) = (q[0], q[0]);
            if plain && (y as f32) >= iy0 && (y as f32) < iy1 {
                let (w0, w1) = plain_window_span(g, y);
                f0 = (ix0.max(0.0) as u32).max(q[0]).max(w0);
                f1 = (ix1.max(0.0) as u32).min(q[2]).min(w1).max(f0);
            }
            if f0 == f1 {
                (f0, f1) = (q[2], q[2]);
            }
            let py = y as f32 + 0.5;
            let row = fb.row(y as usize);
            for x in (q[0]..f0).chain(f1..q[2]) {
                let px = x as f32 + 0.5;
                let cov = rect_coverage(p, half, center, radius, px, py);
                let alpha = a * cov * develop_mask(&p.mask, px, py) * window_mask(g, px, py);
                if alpha != 0.0 {
                    row[x as usize] = blend(row[x as usize], rgb, alpha);
                }
            }
            if stroke > 0.0 || f0 >= f1 || a == 0.0 {
                continue;
            }
            if a == 1.0 {
                row[f0 as usize..f1 as usize].fill(pack(rgb[0], rgb[1], rgb[2], 1.0));
                continue;
            }
            for d in &mut row[f0 as usize..f1 as usize] {
                if *d != memo.0 {
                    memo = (*d, blend(*d, rgb, a));
                }
                *d = memo.1;
            }
        }
    }

    /// The idle field, dot by dot (see the module docs); equal to `field_alpha` per pixel.
    fn field(&self, fb: &mut Rows<'_>, p: &Prim, g: &Globals, q: [u32; 4]) {
        let f = FieldParams::of(p);
        // Dots past 0.9 of the mask radii have no opacity.
        let reach = |e: f32| ((0.9 * e) / f.pitch).ceil() as i64 + 1;
        let (lx, ly) = (reach(f.extra.0), reach(f.extra.1));
        let n_range = |lo: u32, hi: u32, c: f32, l: i64| {
            let a = f.lattice(lo as f32 + 0.5, c) as i64;
            let b = f.lattice(hi as f32 - 0.5, c) as i64;
            (a.min(b).max(-l), a.max(b).min(l))
        };
        let (nx0, nx1) = n_range(q[0], q[2], f.c.0, lx);
        let (ny0, ny1) = n_range(q[1], q[3], f.c.1, ly);
        let rgb = [p.color[0], p.color[1], p.color[2]];

        for ny in ny0..=ny1 {
            for nx in nx0..=nx1 {
                let n = (nx as f32, ny as f32);
                let Some(dot) = f.dot(p, g, self.atlas, n) else { continue };
                let r = dot.radius + 1.5;
                let x0 = ((dot.pos.0 - r).floor().max(q[0] as f32)) as u32;
                let x1 = ((dot.pos.0 + r).ceil().min(q[2] as f32)) as u32;
                let y0 = ((dot.pos.1 - r).floor().max(q[1] as f32)) as u32;
                let y1 = ((dot.pos.1 + r).ceil().min(q[3] as f32)) as u32;
                for y in y0..y1 {
                    let py = y as f32 + 0.5;
                    if f.lattice(py, f.c.1) != n.1 {
                        continue;
                    }
                    let row = fb.row(y as usize);
                    for x in x0..x1 {
                        let px = x as f32 + 0.5;
                        if f.lattice(px, f.c.0) != n.0 {
                            continue;
                        }
                        let cov = (dot.radius - length(px - dot.pos.0, py - dot.pos.1) + 0.5).clamp(0.0, 1.0);
                        let a = dot.alpha * cov * develop_mask(&p.mask, px, py) * window_mask(g, px, py);
                        if a != 0.0 {
                            row[x as usize] = blend(row[x as usize], rgb, a);
                        }
                    }
                }
            }
        }
    }
}
fn quad(p: &Prim, size: (u32, u32), clip: &PxRect) -> Option<[u32; 4]> {
    let [mut x, mut y, mut w, mut h] = p.rect;
    if matches!(p.kind, kind::RECT | kind::CIRCLE | kind::GEAR) {
        (x, y, w, h) = (x - 1.0, y - 1.0, w + 2.0, h + 2.0);
    }
    let lo = (x.max(p.clip[0]), y.max(p.clip[1]));
    let hi = ((x + w).min(p.clip[2]).max(lo.0), (y + h).min(p.clip[3]).max(lo.1));
    let first = |v: f32, n: u32| {
        let snapped = (v * 256.0).round() / 256.0;
        (snapped - 0.5).ceil().clamp(0.0, n as f32) as u32
    };
    let q = [
        first(lo.0, size.0).max(clip.x0.max(0) as u32),
        first(lo.1, size.1).max(clip.y0.max(0) as u32),
        first(hi.0, size.0).min(clip.x1.max(0) as u32),
        first(hi.1, size.1).min(clip.y1.max(0) as u32),
    ];
    (q[0] < q[2] && q[1] < q[3]).then_some(q)
}

/// Columns of row `y` where the window mask is exactly 1.
fn plain_window_span(g: &Globals, y: u32) -> (u32, u32) {
    let (w, h) = g.size_px;
    if g.radius <= 0.0 {
        return (0, w);
    }
    if y == 0 || y + 1 >= h {
        return (0, 0);
    }
    let corner = g.radius.ceil() as u32 + 2;
    if y < corner || y + corner >= h { (corner.min(w), w.saturating_sub(corner)) } else { (1, w - 1) }
}

/// `src * a + dst * (255 - a)` / 255 on all four channels, two channels per 32-bit lane.
#[inline(always)]
fn lerp_px(dst: u32, src: u32, a: u32) -> u32 {
    let ia = 255 - a;
    let rb = (src & 0x00FF_00FF) * a + (dst & 0x00FF_00FF) * ia + 0x0080_0080;
    let rb = ((rb + ((rb >> 8) & 0x00FF_00FF)) >> 8) & 0x00FF_00FF;
    let ag = ((src >> 8) & 0x00FF_00FF) * a + ((dst >> 8) & 0x00FF_00FF) * ia + 0x0080_0080;
    let ag = (ag + ((ag >> 8) & 0x00FF_00FF)) & 0xFF00_FF00;
    rb | ag
}

/// The same travelling envelope over stationary dots as activity.wgsl. Its
/// coefficients are constant for an entire file and the gaps are transparent.
struct Activity {
    dx: f32,
    dy: f32,
    pitch_inv: f32,
    phase: f32,
}

impl Activity {
    fn new(w: f32, h: f32, scale: f32, phase: f32) -> Self {
        Self { dx: 0.72 / w, dy: 0.28 / h, pitch_inv: 0.2 / scale, phase }
    }

    #[inline]
    fn coverage(&self, x: f32, y: f32) -> f32 {
        let gap = (x * self.dx + y * self.dy - self.phase).abs();
        let d = gap.min(1. - gap) / 0.255;
        if d >= 1. {
            return 0.;
        }
        let band = 1. - d * d;
        let u = (x * self.pitch_inv).fract() - 0.5;
        let v = (y * self.pitch_inv).fract() - 0.5;
        let dots = ((0.093 - (u * u + v * v)) * 14.).clamp(0., 1.);
        band * band * (0.035 + 0.29 * dots)
    }
}

fn unorm(v: f32) -> u32 {
    (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u32
}

fn pack(r: f32, g: f32, b: f32, a: f32) -> u32 {
    (unorm(a) << 24) | (unorm(r) << 16) | (unorm(g) << 8) | unorm(b)
}

/// `prim.wgsl` returns `(rgb · a, a)`; the blend state is premultiplied over.
#[inline]
fn blend(dst: u32, rgb: [f32; 3], a: f32) -> u32 {
    let k = 1.0 - a;
    let d = |shift: u32| ((dst >> shift) & 0xFF) as f32 / 255.0;
    pack(rgb[0] * a + d(16) * k, rgb[1] * a + d(8) * k, rgb[2] * a + d(0) * k, a + d(24) * k)
}

fn length(x: f32, y: f32) -> f32 {
    (x * x + y * y).sqrt()
}

fn mix(a: f32, b: f32, t: f32) -> f32 {
    a * (1.0 - t) + b * t
}

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn sd_round_box(px: f32, py: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = px.abs() - hx + r;
    let qy = py.abs() - hy + r;
    length(qx.max(0.0), qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

/// The integer lattice hash of RENDERING_WITHOUT_GPU 5.1.
#[inline]
fn hash21(px: f32, py: f32) -> f32 {
    let (ix, iy) = (px as i32 as u32, py as i32 as u32);
    let mut h = ix.wrapping_mul(0x8da6_b343) ^ iy.wrapping_mul(0xd816_3841);
    h = (h ^ (h >> 16)).wrapping_mul(0x7feb_352d);
    h = (h ^ (h >> 15)).wrapping_mul(0x846c_a68b);
    h ^= h >> 16;
    (h >> 8) as f32 * (1.0 / 16_777_216.0)
}

fn vnoise(px: f32, py: f32) -> f32 {
    let (ix, iy) = (px.floor(), py.floor());
    let (fx, fy) = (px - ix, py - iy);
    let (ux, uy) = (fx * fx * (3.0 - 2.0 * fx), fy * fy * (3.0 - 2.0 * fy));
    let a = hash21(ix, iy);
    let b = hash21(ix + 1.0, iy);
    let c = hash21(ix, iy + 1.0);
    let d = hash21(ix + 1.0, iy + 1.0);
    mix(mix(a, b, ux), mix(c, d, ux), uy)
}

fn erf_approx(x: f32) -> f32 {
    let s = if x > 0.0 {
        1.0
    } else if x < 0.0 {
        -1.0
    } else {
        0.0
    };
    let a = x.abs();
    let mut r = 1.0 + (0.278393 + (0.230389 + 0.078108 * (a * a)) * a) * a;
    r *= r;
    s - s / (r * r)
}

fn window_mask(g: &Globals, px: f32, py: f32) -> f32 {
    if g.radius <= 0.0 {
        return 1.0;
    }
    let (hx, hy) = (g.size.0 * 0.5, g.size.1 * 0.5);
    let d = sd_round_box(px - hx, py - hy, hx, hy, g.radius);
    (0.5 - d).clamp(0.0, 1.0)
}

fn develop_mask(m: &[f32; 4], px: f32, py: f32) -> f32 {
    if m[0] >= 1.0 {
        return 1.0;
    }
    let (lx, ly) = (px - m[2], py - m[3]);
    let (cx, cy) = ((lx / m[1]).floor(), (ly / m[1]).floor());
    let (ox, oy) = ((cx + 0.5) * m[1], (cy + 0.5) * m[1]);
    let delay = hash21(cx + 7.0, cy + 3.0) * 0.4;
    let grow = ((m[0] - delay) / 0.6).clamp(0.0, 1.0);
    let r = grow * m[1] * 0.75;
    (r - length(lx - ox, ly - oy) + 0.5).clamp(0.0, 1.0)
}

fn rect_coverage(p: &Prim, half: (f32, f32), center: (f32, f32), radius: f32, px: f32, py: f32) -> f32 {
    let d = sd_round_box(px - center.0, py - center.1, half.0, half.1, radius);
    let fill = (0.5 - d).clamp(0.0, 1.0);
    if p.p0[1] > 0.0 {
        return fill - (0.5 - (d + p.p0[1])).clamp(0.0, 1.0);
    }
    fill
}

fn circle_coverage(p: &Prim, px: f32, py: f32) -> f32 {
    let (cx, cy) = (p.rect[0] + p.rect[2] * 0.5, p.rect[1] + p.rect[3] * 0.5);
    let d = length(px - cx, py - cy) - p.rect[2] * 0.5;
    if p.p0[1] > 0.0 {
        return (p.p0[1] * 0.5 + 0.5 - d.abs()).clamp(0.0, 1.0);
    }
    (0.5 - d).clamp(0.0, 1.0)
}

fn line_coverage(p: &Prim, px: f32, py: f32) -> f32 {
    let (pax, pay) = (px - p.p0[0], py - p.p0[1]);
    let (bax, bay) = (p.p0[2] - p.p0[0], p.p0[3] - p.p0[1]);
    let h = ((pax * bax + pay * bay) / (bax * bax + bay * bay).max(1e-6)).clamp(0.0, 1.0);
    let d = length(pax - bax * h, pay - bay * h) - p.p1[0] * 0.5;
    (0.5 - d).clamp(0.0, 1.0)
}

fn shadow_coverage(p: &Prim, px: f32, py: f32) -> f32 {
    let k = 1.0 / (std::f32::consts::SQRT_2 * p.p1[0].max(0.01));
    let ix = 0.5 * (erf_approx((px - p.p0[0]) * k) - erf_approx((px - p.p0[2]) * k));
    let iy = 0.5 * (erf_approx((py - p.p0[1]) * k) - erf_approx((py - p.p0[3]) * k));
    (ix * iy).clamp(0.0, 1.0)
}

fn smin(a: f32, b: f32, k: f32) -> f32 {
    let h = (0.5 + 0.5 * (b - a) / k).clamp(0.0, 1.0);
    mix(b, a, h) - k * h * (1.0 - h)
}

fn gear_coverage(p: &Prim, px: f32, py: f32) -> f32 {
    let s = p.p0[1];
    let w = (s + 0.25).floor().max(1.0) / s;
    let outer = p.p0[2] - w * 0.5;
    let root = outer * 0.72;
    let (cx, cy) = (p.rect[0] + p.rect[2] * 0.5, p.rect[1] + p.rect[3] * 0.5);
    let (cs, sn) = ((-p.p0[0]).cos(), (-p.p0[0]).sin());
    let (dx, dy) = ((px - cx) / s, (py - cy) / s);
    let (qx, qy) = (dx * cs - dy * sn, dx * sn + dy * cs);
    let r = length(qx, qy);
    let sector = std::f32::consts::FRAC_PI_3;
    // The shader's literal, which rounds one ulp below `FRAC_PI_2`; kept so the teeth match.
    #[allow(clippy::approx_constant)]
    let a = qy.atan2(qx) + 1.570_796_3;
    let af = a - sector * (a / sector).round_ties_even();
    let (sx, sy) = (r * af.cos(), r * af.sin());
    let tooth_len = outer - root + 2.0;
    let tooth = sd_round_box(sx - (outer - tooth_len * 0.5), sy, tooth_len * 0.5, outer * 0.3, 0.75);
    let d = smin(r - root, tooth, 0.8);
    let outline = ((w * 0.5 - d.abs()) * s + 0.5).clamp(0.0, 1.0);
    let ring = ((w * 0.5 - (r - 2.5).abs()) * s + 0.5).clamp(0.0, 1.0);
    outline.max(ring)
}

fn dot_grid_coverage(p: &Prim, px: f32, py: f32) -> f32 {
    let pitch = p.p0[0];
    let (lx, ly) = (px - p.rect[0], py - p.rect[1]);
    let (nx, ny) = ((lx / pitch).floor(), (ly / pitch).floor());
    let (cx, cy) = (((nx + 0.5) * pitch).floor() + 0.5, ((ny + 0.5) * pitch).floor() + 0.5);
    (p.p0[1] - length(lx - cx, ly - cy) + 0.5).clamp(0.0, 1.0)
}

fn glyph_coverage(atlas: &[u8], p: &Prim, px: f32, py: f32) -> f32 {
    let x = (p.p1[0] + (px - p.rect[0])) as u32;
    let y = (p.p1[1] + (py - p.rect[1])) as u32;
    if x >= ATLAS_SIZE || y >= ATLAS_SIZE {
        return 0.0;
    }
    f32::from(atlas[(y * ATLAS_SIZE + x) as usize]) / 255.0
}

struct FieldParams {
    pitch: f32,
    /// `1 − contraction`.
    keep: f32,
    gain: f32,
    still: bool,
    c: (f32, f32),
    extra: (f32, f32),
}

/// One lattice dot: where it is drawn, its radius and its opacity before coverage.
struct Dot {
    pos: (f32, f32),
    radius: f32,
    alpha: f32,
}

impl FieldParams {
    fn of(p: &Prim) -> FieldParams {
        FieldParams {
            pitch: p.p0[0],
            keep: 1.0 - p.p0[2].clamp(0.0, 0.95),
            gain: p.p0[3],
            still: p.flags & 1 != 0,
            c: (p.p2[0], p.p2[1]),
            extra: (p.extra[0].max(1.0), p.extra[1].max(1.0)),
        }
    }

    /// The lattice index of the dot nearest to `pos` on one axis (centre `c`).
    fn lattice(&self, pos: f32, c: f32) -> f32 {
        let q = c + (pos - c) / self.keep;
        ((q - c) / self.pitch).round_ties_even()
    }

    /// Dot `n`, or `None` where the shader's opacity for it is 0.
    fn dot(&self, p: &Prim, g: &Globals, atlas: &[u8], n: (f32, f32)) -> Option<Dot> {
        let dq = (self.c.0 + n.0 * self.pitch, self.c.1 + n.1 * self.pitch);
        let pos = (self.c.0 + (dq.0 - self.c.0) * self.keep, self.c.1 + (dq.1 - self.c.1) * self.keep);
        let e = length((dq.0 - self.c.0) / self.extra.0, (dq.1 - self.c.1) / self.extra.1);
        let mut mask = 1.0 - smoothstep(0.45, 0.9, e);
        if mask == 0.0 {
            return None;
        }
        if !self.still {
            let phase = g.time / 7.0;
            mask *= 1.0 + 0.1 * (2.0 * vnoise(n.0 * 0.09 + phase, n.1 * 0.09 + phase * 0.61) - 1.0);
        }
        mask *= ((p.p1[3] * 1.3 - e) / 0.3).clamp(0.0, 1.0);
        if p.flags >> 31 != 0 {
            let cols = ((p.flags >> 1) & 0x7F) as i64;
            let rows = ((p.flags >> 8) & 0x7F) as i64;
            let n0 = (((p.flags >> 15) & 0xFF) as i64 - 128, ((p.flags >> 23) & 0xFF) as i64 - 128);
            let rel = (n.0 as i64 - n0.0, n.1 as i64 - n0.1);
            if rel.0 >= 0 && rel.1 >= 0 && rel.0 < cols && rel.1 < rows {
                let size = ATLAS_SIZE as i64;
                let (x, y) = (p.p2[2] as i64 + rel.0, p.p2[3] as i64 + rel.1);
                let v =
                    if (0..size).contains(&x) && (0..size).contains(&y) { atlas[(y * size + x) as usize] } else { 0 };
                mask *= f32::from(v) / 255.0;
            }
        }
        let lens = (1.0 - smoothstep(0.0, 150.0 * g.scale, length(pos.0 - p.p1[0], pos.1 - p.p1[1]))) * p.p1[2];
        let alpha = (p.color[3] * self.gain + 0.22 * lens) * mask;
        let radius = p.p0[1] + 0.45 * g.scale * lens;
        (alpha != 0.0).then_some(Dot { pos, radius, alpha })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{Point, Rect};
    use crate::scene::{FieldParams as SceneField, KnockoutGrid};
    use crate::theme::Rgba;

    fn rgba(px: u32) -> [u8; 4] {
        [(px >> 16) as u8, (px >> 8) as u8, px as u8, (px >> 24) as u8]
    }

    /// `field_color` evaluated at one pixel, as the shader does it (the reference for the
    /// per-dot path).
    fn field_alpha(f: &FieldParams, p: &Prim, g: &Globals, atlas: &[u8], px: f32, py: f32) -> f32 {
        let n = (f.lattice(px, f.c.0), f.lattice(py, f.c.1));
        let Some(dot) = f.dot(p, g, atlas, n) else { return 0.0 };
        let cov = (dot.radius - length(px - dot.pos.0, py - dot.pos.1) + 0.5).clamp(0.0, 1.0);
        dot.alpha * cov
    }

    fn idle_like(scene: &mut Scene, size: (u32, u32), scale: f32, shape: WindowShape, contraction: f32) {
        scene.begin(size, scale, 12.5, shape);
        let (w, h) = (size.0 as f32 / scale, size.1 as f32 / scale);
        let radius = match shape {
            WindowShape::Shader { radius } => radius,
            WindowShape::Os => 0.0,
        };
        scene.rect(Layer::Surface, Rect::new(0.0, 0.0, w, h), color::CANVAS_BASE, radius);
        let field = SceneField {
            pitch: 14.0,
            radius: 1.0,
            contraction,
            gain: 1.0,
            lens: Point::new(w * 0.4, h * 0.5),
            lens_strength: 0.7,
            intro: 0.8,
            center: Point::new(w * 0.5, h * 0.5),
            radii: (w * 0.45, h * 0.45),
            knockout: Some(KnockoutGrid { atlas: (40, 30), n0: (-4, -2), cols: 9, rows: 5 }),
            still: false,
        };
        scene.field(Layer::Surface, Rect::new(0.0, 0.0, w, h), field, color::PRIMARY_INK.with_alpha(0.16));
        scene.rect(Layer::Content, Rect::new(30.5, 20.25, 80.0, 40.0), color::HAIRLINE_2, 6.0);
        scene.stroke_rect(Layer::Content, Rect::new(10.0, 10.0, 120.0, 60.0), color::HAIRLINE_3, 2.0, 4.0);
        scene.circle(Layer::Chrome, Point::new(26.0, 26.0), 6.0, color::PRIMARY_INK.fade(0.3));
        scene.gear(Layer::Chrome, Point::new(w - 27.0, 26.0), 16.0, 20.0, color::PRIMARY_INK.fade(0.5));
        scene.line(Layer::Chrome, Point::new(20.0, 20.0), Point::new(32.0, 32.0), 1.0, color::CANVAS_BASE);
        scene.shadow(Layer::Overlay, Rect::new(200.0, 100.0, 60.0, 20.0), 4.0, Rgba::hex(0x000000).fade(0.5));
        scene.dot_grid(Layer::Content, Rect::new(300.0, 40.0, 100.0, 80.0), 8.0, 1.0, color::MUTED_INK);
    }

    fn knockout_atlas(r: &mut Raster) {
        let data: Vec<u8> = (0..45u32).map(|i| (i * 37 % 256) as u8).collect();
        r.upload_glyphs(&[GlyphUpload { x: 40, y: 30, w: 9, h: 5, data }]);
    }

    #[test]
    fn os_canvas_is_the_exact_token() {
        let mut scene = Scene::new();
        scene.begin((64, 32), 1.0, 0.0, WindowShape::Os);
        scene.rect(Layer::Surface, Rect::new(0.0, 0.0, 64.0, 32.0), color::CANVAS_BASE, 0.0);
        let mut r = Raster::new();
        let f = r.draw(&scene).expect("supported");
        assert!(f.pixels.iter().all(|&p| rgba(p) == [0x14, 0x14, 0x15, 0xFF]));
    }

    #[test]
    fn shader_shape_cuts_transparent_corners() {
        let mut scene = Scene::new();
        scene.begin((80, 40), 2.0, 0.0, WindowShape::Shader { radius: 10.0 });
        scene.rect(Layer::Surface, Rect::new(0.0, 0.0, 40.0, 20.0), color::CANVAS_BASE, 10.0);
        let mut r = Raster::new();
        let f = r.draw(&scene).expect("supported");
        assert_eq!(f.pixels[0], 0, "corner pixel is transparent");
        assert_eq!(rgba(f.pixels[20 * 80 + 40]), [0x14, 0x14, 0x15, 0xFF], "centre is opaque canvas");
    }

    #[test]
    fn rect_interior_shortcut_equals_the_shader_path() {
        for (scale, shape) in [
            (1.0, WindowShape::Os),
            (1.25, WindowShape::Shader { radius: 10.0 }),
            (2.0, WindowShape::Shader { radius: 10.0 }),
        ] {
            let mut scene = Scene::new();
            let size = ((300.0 * scale) as u32, (140.0 * scale) as u32);
            idle_like(&mut scene, size, scale, shape, 0.0);
            let mut fast = Raster::new();
            let mut slow = Raster::new();
            slow.fast_rects = false;
            let a = fast.draw(&scene).expect("supported").clone();
            let b = slow.draw(&scene).expect("supported").clone();
            assert_eq!(a, b, "scale {scale}");
        }
    }

    #[test]
    fn field_per_dot_equals_the_per_pixel_shader() {
        for (scale, contraction) in [(1.0, 0.0), (2.0, 0.0), (1.5, 0.6), (1.25, 0.95)] {
            let mut scene = Scene::new();
            let size = ((300.0 * scale) as u32, (140.0 * scale) as u32);
            scene.begin(size, scale, 3.25, WindowShape::Os);
            let (w, h) = (300.0, 140.0);
            let field = SceneField {
                pitch: 14.0,
                radius: 1.0,
                contraction,
                gain: 1.2,
                lens: Point::new(120.0, 70.0),
                lens_strength: 1.0,
                intro: 0.9,
                center: Point::new(w * 0.5, h * 0.5),
                radii: (w * 0.42, h * 0.4),
                knockout: Some(KnockoutGrid { atlas: (40, 30), n0: (-4, -2), cols: 9, rows: 5 }),
                still: false,
            };
            scene.field(
                Layer::Surface,
                Rect::new(3.0, 2.5, w - 6.0, h - 5.0),
                field,
                color::PRIMARY_INK.with_alpha(0.16),
            );
            let mut r = Raster::new();
            knockout_atlas(&mut r);
            let got = r.draw(&scene).expect("supported").clone();

            // Reference: every pixel of the quad through `field_color`.
            let p = scene.layer(Layer::Surface)[0];
            let g = Globals {
                scale,
                time: 3.25,
                radius: 0.0,
                size: (size.0 as f32, size.1 as f32),
                size_px: size,
                reduced: false,
            };
            let f = FieldParams::of(&p);
            let q = quad(&p, size, &PxRect::new(0, 0, size.0 as i32, size.1 as i32)).expect("visible");
            let canvas = pack(color::CANVAS_BASE.r, color::CANVAS_BASE.g, color::CANVAS_BASE.b, 1.0);
            let mut want = vec![canvas; got.pixels.len()];
            for y in q[1]..q[3] {
                for x in q[0]..q[2] {
                    let a = field_alpha(&f, &p, &g, &r.atlas, x as f32 + 0.5, y as f32 + 0.5);
                    if a != 0.0 {
                        let i = (y * size.0 + x) as usize;
                        want[i] = blend(want[i], [p.color[0], p.color[1], p.color[2]], a);
                    }
                }
            }
            let differing = got.pixels.iter().zip(&want).filter(|(a, b)| a != b).count();
            assert_eq!(differing, 0, "scale {scale}, contraction {contraction}");
            assert!(want.iter().any(|&v| v != canvas), "the field drew something");
        }
    }

    #[test]
    fn live_image_upload_invalidates_the_cached_pixels() {
        let mut scene = Scene::new();
        scene.begin((40, 40), 1.0, 0.0, WindowShape::Os);
        scene.image(
            Layer::Surface,
            Rect::new(0.0, 0.0, 40.0, 40.0),
            crate::scene::ImageParams { uv_px: [0.5, 0.5, 1.5, 1.5], veil: 0.0, curve: 0.0, pulse: 0.0 },
            1.0,
        );
        let mut raster = Raster::new();
        for value in [42, 175] {
            raster.upload_previews(2, &[PreviewUpload { x: 0, y: 0, w: 2, h: 2, data: vec![value; 4] }]);
            let frame = raster.draw(&scene).unwrap();
            assert!(frame.pixels.iter().all(|&p| rgba(p) == [value, value, value, 255]));
        }
    }

    #[test]
    fn quads_follow_the_top_left_rule() {
        let p =
            Prim { kind: kind::GLYPH, rect: [10.5, 3.5, 2.0, 1.0], clip: [-1e6, -1e6, 1e6, 1e6], ..Prim::default() };
        // Centres 10.5 and 11.5 are in, 12.5 (the right edge) is out; same vertically.
        assert_eq!(quad(&p, (64, 64), &PxRect::new(0, 0, 64, 64)), Some([10, 3, 12, 4]));
        let r = Prim { kind: kind::RECT, rect: [0.0, 0.0, 4.0, 4.0], clip: [-1e6, -1e6, 1e6, 1e6], ..Prim::default() };
        assert_eq!(
            quad(&r, (64, 64), &PxRect::new(0, 0, 64, 64)),
            Some([0, 0, 5, 5]),
            "grown by 1 px, clipped to the frame"
        );
    }

    #[test]
    fn uploads_land_in_the_atlas_and_hand_over_the_rows_used() {
        assert!(Raster::new().into_atlas().is_empty());
        let mut r = Raster::new();
        r.upload_glyphs(&[GlyphUpload { x: 2, y: 1, w: 2, h: 2, data: vec![10, 20, 30, 40] }]);
        r.upload_glyphs(&[GlyphUpload { x: 0, y: 0, w: 1, h: 1, data: vec![5] }]);
        let ups = r.into_atlas();
        let s = ATLAS_SIZE as usize;
        let [up] = ups.as_slice() else { panic!("one upload, got {}", ups.len()) };
        assert_eq!((up.x, up.y, up.w, up.h, up.data.len()), (0, 0, ATLAS_SIZE, 3, 3 * s));
        assert_eq!(up.data[0], 5);
        assert_eq!([up.data[s + 2], up.data[s + 3], up.data[2 * s + 2], up.data[2 * s + 3]], [10, 20, 30, 40]);
    }
}
