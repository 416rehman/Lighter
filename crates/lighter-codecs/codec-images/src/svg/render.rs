//! Rendering with resvg for verification and previews, with resource access locked down: no file
//! or network access, embedded images size-checked, fonts from the system loaded once.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use image::RgbaImage;
use resvg::{tiny_skia, usvg};

use super::expand::{self, Expansion};
use super::{cost, dom, entities};

/// Verification renders have this long edge. 512 px magnifies small icons enough, and
/// canvas-relative precision keeps errors proportional on large drawings.
pub(crate) const VERIFY_EDGE: u32 = 512;
/// Verification renders are averaged from a render this many times larger per axis. The
/// rasterizer quantizes coverage to a few sub-scanlines, so a sub-pixel move of an edge would
/// otherwise show as a jump of a quarter of the full range in single pixels.
const VERIFY_SUPERSAMPLE: u32 = 4;
/// Largest difference of one 8-bit channel treated as identical. Exact rewrites (a translation
/// applied to path data) still change the renderer's f32 arithmetic, which shifts antialiased
/// edges by a level or two.
pub(crate) const SAME: u8 = 4;
/// Embedded raster images larger than this are not decoded.
const MAX_EMBEDDED_PIXELS: u64 = 32_000_000;
/// Embedded SVG images get the same entity check as the document.
const MAX_EMBEDDED_ENTITY_EXPANSION: usize = 4 * 1024 * 1024;
/// Most bytes of embedded images one parse decodes, counting every instance: usvg decodes a data
/// URL again for each `<use>` of an image and each marker vertex that draws one.
const MAX_EMBEDDED_BYTES: u64 = 256 * 1024 * 1024;
/// SVG images inside SVG images inside the document are drawn; deeper ones are left out.
const MAX_EMBEDDED_DEPTH: u32 = 2;

static FONTS: LazyLock<Fonts> = LazyLock::new(|| Fonts {
    system: usvg::FontdbResolver::system(),
    fallbacks: Mutex::new(HashMap::new()),
    loaded: Mutex::new(HashMap::new()),
});

/// Remembered fallback lookups and loaded faces are dropped past these counts.
const MAX_REMEMBERED_FALLBACKS: usize = 4096;
const MAX_REMEMBERED_FACES: usize = 32;

/// A character and the faces already tried for it.
type FallbackQuery = (char, Vec<usvg::FontKey>);

/// The system fonts, with lookups remembered across parses: every candidate is parsed again, and
/// finding a fallback face for a character scans the character map of every installed font.
struct Fonts {
    system: usvg::FontdbResolver,
    fallbacks: Mutex<HashMap<FallbackQuery, Option<usvg::FontKey>>>,
    loaded: Mutex<HashMap<usvg::FontKey, usvg::FontData>>,
}

impl usvg::FontResolver for Fonts {
    fn select_font(&self, font: &usvg::Font) -> Option<usvg::FontKey> {
        self.system.select_font(font)
    }

    fn select_fallback(&self, c: char, font: &usvg::Font, used: &[usvg::FontKey]) -> Option<usvg::FontKey> {
        let key = (c, used.to_vec());
        if let Some(found) = self.fallbacks.lock().unwrap_or_else(PoisonError::into_inner).get(&key) {
            return *found;
        }
        let found = self.system.select_fallback(c, font, used);
        let mut fallbacks = self.fallbacks.lock().unwrap_or_else(PoisonError::into_inner);
        if fallbacks.len() >= MAX_REMEMBERED_FALLBACKS {
            fallbacks.clear();
        }
        fallbacks.insert(key, found);
        found
    }

    fn load(&self, key: usvg::FontKey) -> Option<usvg::FontData> {
        if let Some(data) = self.loaded.lock().unwrap_or_else(PoisonError::into_inner).get(&key) {
            return Some(data.clone());
        }
        let data = self.system.load(key)?;
        let mut loaded = self.loaded.lock().unwrap_or_else(PoisonError::into_inner);
        if loaded.len() >= MAX_REMEMBERED_FACES {
            loaded.clear();
        }
        loaded.insert(key, data.clone());
        Some(data)
    }
}

fn options() -> usvg::Options {
    usvg::Options { max_depth: super::dom::MAX_DEPTH as u32 * 2, ..usvg::Options::default() }
}

/// What the embedded images of one parse have used so far, nested documents included.
#[derive(Default)]
struct Embedded {
    bytes: AtomicU64,
    elements: AtomicU64,
    depth: AtomicU32,
    exceeded: AtomicBool,
}

impl Embedded {
    /// Adds to a running total; false (and the parse marked as over the limit) when it passes
    /// `limit`.
    fn charge(&self, total: &AtomicU64, amount: u64, limit: u64) -> bool {
        let before = total.fetch_add(amount, Ordering::Relaxed);
        let within = before.saturating_add(amount) <= limit;
        if !within {
            self.exceeded.store(true, Ordering::Relaxed);
        }
        within
    }

    fn resolve(
        &self,
        mime: &str,
        data: Arc<Vec<u8>>,
        opts: &usvg::Options,
        resolvers: &usvg::Resolvers<'_>,
    ) -> Option<usvg::ImageKind> {
        if self.exceeded.load(Ordering::Relaxed) || !self.charge(&self.bytes, data.len() as u64, MAX_EMBEDDED_BYTES) {
            return None;
        }
        let is_svg = mime == "image/svg+xml" || (mime == "text/plain" && imagesize::blob_size(&data).is_err());
        if !is_svg {
            let size = imagesize::blob_size(&data).ok()?;
            if (size.width as u64).saturating_mul(size.height as u64) > MAX_EMBEDDED_PIXELS {
                return None;
            }
            return (usvg::ImageHrefResolver::default_data_resolver())(mime, data, opts, resolvers);
        }
        let text = std::str::from_utf8(&data).ok()?;
        entities::check(text, MAX_EMBEDDED_ENTITY_EXPANSION).ok()?;
        let expansion = Expansion::of(&dom::parse(text).ok()?.root);
        if !self.charge(&self.elements, expansion.elements, expand::MAX_ELEMENTS)
            || !self.charge(&self.bytes, expansion.bytes, MAX_EMBEDDED_BYTES)
        {
            return None;
        }
        if self.depth.load(Ordering::Relaxed) >= MAX_EMBEDDED_DEPTH {
            return None;
        }
        self.depth.fetch_add(1, Ordering::Relaxed);
        let tree = (usvg::ImageHrefResolver::default_data_resolver())(mime, data, opts, resolvers);
        self.depth.fetch_sub(1, Ordering::Relaxed);
        tree
    }
}

fn resolvers(embedded: &Arc<Embedded>) -> usvg::Resolvers<'static> {
    let embedded = Arc::clone(embedded);
    usvg::Resolvers {
        image_href: usvg::ImageHrefResolver {
            resolve_data: Box::new(move |mime, data, opts, resolvers| embedded.resolve(mime, data, opts, resolvers)),
            // External files and URLs are never read: output must not depend on the machine.
            resolve_string: Box::new(|_, _, _| None),
        },
        font: &*FONTS,
    }
}

/// Parses SVG text for rendering.
pub(crate) fn parse(text: &str) -> Result<usvg::Tree, String> {
    let embedded = Arc::new(Embedded::default());
    let tree = usvg::Tree::from_str(text, &options(), &resolvers(&embedded)).map_err(|e| e.to_string())?;
    if embedded.exceeded.load(Ordering::Relaxed) {
        return Err("its embedded images are too large to render".into());
    }
    Ok(tree)
}

/// A render in premultiplied RGBA.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Raster {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// Intrinsic size of the tree in px.
pub(crate) fn size(tree: &usvg::Tree) -> (f32, f32) {
    let s = tree.size();
    (s.width(), s.height())
}

/// Pixel size of a render whose long edge is `long_edge` px.
fn dims(tree: &usvg::Tree, long_edge: u32) -> Option<(u32, u32)> {
    let (w, h) = size(tree);
    if !(w > 0.0 && h > 0.0 && w.is_finite() && h.is_finite()) {
        return None;
    }
    let scale = long_edge as f32 / w.max(h);
    Some((((w * scale).round() as u32).clamp(1, long_edge), ((h * scale).round() as u32).clamp(1, long_edge)))
}

/// Renders `tree` scaled to `width`×`height` px, unless the render would exceed the memory or
/// time limits.
pub(super) fn render_into(tree: &usvg::Tree, width: u32, height: u32, crop: bool) -> Result<Raster, String> {
    let (w, h) = size(tree);
    let (sx, sy) = (width as f32 / w, height as f32 / h);
    let transform = if crop {
        let scale = sx.max(sy);
        let dx = (width as f32 - w * scale) * 0.5;
        let dy = (height as f32 - h * scale) * 0.5;
        tiny_skia::Transform::from_row(scale, 0.0, 0.0, scale, dx, dy)
    } else {
        tiny_skia::Transform::from_scale(sx, sy)
    };
    cost::check(tree, width, height, transform).map_err(cost::Excess::reason)?;
    let mut pixmap = tiny_skia::Pixmap::new(width, height).ok_or("the drawing has no size")?;
    resvg::render(tree, transform, &mut pixmap.as_mut());
    Ok(Raster { width, height, data: pixmap.take() })
}

/// A verification render: the image compared, and the same at twice the resolution for telling
/// where antialiasing put an edge apart from real differences.
pub(crate) struct Verification {
    pub image: Raster,
    pub fine: Raster,
}

impl Verification {
    /// Renders `tree`, also returning the full-resolution render the comparison images are
    /// averaged from.
    pub(crate) fn render(tree: &usvg::Tree) -> Result<(Verification, Raster), String> {
        let (w, h) = dims(tree, VERIFY_EDGE).ok_or("the drawing has no size")?;
        let ss = VERIFY_SUPERSAMPLE;
        let full = render_into(tree, w * ss, h * ss, false)?;
        let fine = Raster { width: w * 2, height: h * 2, data: box_down(&full.data, w * ss, w * 2, h * 2, ss / 2) };
        let image = Raster { width: w, height: h, data: box_down(&fine.data, w * 2, w, h, 2) };
        Ok((Verification { image, fine }, full))
    }
}

/// Per-channel minimum and maximum over each pixel's 3×3 neighbourhood, transparent black beyond
/// the border.
pub(crate) struct Neighbourhood {
    min: Vec<u8>,
    max: Vec<u8>,
}

impl Neighbourhood {
    pub(crate) fn of(r: &Raster) -> Neighbourhood {
        let stride = r.width as usize * 4;
        Neighbourhood { min: spread(&r.data, stride, u8::min), max: spread(&r.data, stride, u8::max) }
    }
}

/// Each channel of `src` (RGBA rows `stride` bytes long) combined by `pick` with the same channel
/// of its 8 neighbours. Beyond the border everything is clipped away: transparent black.
/// Separable, and written as whole-slice passes so the compiler vectorizes them.
fn spread<F: Fn(u8, u8) -> u8 + Copy>(src: &[u8], stride: usize, pick: F) -> Vec<u8> {
    // Every pass reads the unmodified input and folds into `out`.
    let fold = |out: &mut [u8], from: &[u8]| out.iter_mut().zip(from).for_each(|(o, v)| *o = pick(*o, *v));
    let clip = |out: &mut [u8]| out.iter_mut().for_each(|o| *o = pick(*o, 0));
    let mut rows = src.to_vec();
    for (out, row) in rows.chunks_exact_mut(stride).zip(src.chunks_exact(stride)) {
        let n = row.len();
        fold(&mut out[4..], &row[..n - 4]);
        fold(&mut out[..n - 4], &row[4..]);
        clip(&mut out[..4]);
        clip(&mut out[n - 4..]);
    }
    let mut out = rows.clone();
    let lines = rows.len() / stride;
    for y in 0..lines {
        let here = &mut out[y * stride..][..stride];
        match y.checked_sub(1) {
            Some(up) => fold(here, &rows[up * stride..][..stride]),
            None => clip(here),
        }
        match (y + 1 < lines).then_some(y + 1) {
            Some(down) => fold(here, &rows[down * stride..][..stride]),
            None => clip(here),
        }
    }
    out
}

/// `candidate` with every pixel that a move of at most one pixel explains replaced by the
/// reference's: each of its channels lies within the reference's 3×3 neighbourhood, and the
/// reference's within the candidate's. What is left are real differences (colors, shapes that
/// appear or vanish, larger moves), not the renderer's choice of where an edge falls.
pub(crate) fn register(reference: &Raster, around: &Neighbourhood, candidate: &Raster) -> Option<Raster> {
    if (reference.width, reference.height) != (candidate.width, candidate.height) {
        return None;
    }
    let near = Neighbourhood::of(candidate);
    // One level of slack for rounding in the renderer and the averaging.
    let within = |v: u8, lo: u8, hi: u8| v.saturating_add(1) >= lo && v <= hi.saturating_add(1);
    let explained: Vec<bool> = candidate
        .data
        .iter()
        .zip(&reference.data)
        .zip(around.min.iter().zip(&around.max))
        .zip(near.min.iter().zip(&near.max))
        .map(|(((&c, &r), (&lo, &hi)), (&near_lo, &near_hi))| within(c, lo, hi) && within(r, near_lo, near_hi))
        .collect();
    let mut data = candidate.data.clone();
    for ((px, ok), reference_px) in
        data.chunks_exact_mut(4).zip(explained.chunks_exact(4)).zip(reference.data.chunks_exact(4))
    {
        if ok.iter().all(|&b| b) {
            px.copy_from_slice(reference_px);
        }
    }
    let (w, h) = (candidate.width / 2, candidate.height / 2);
    Some(Raster { width: w, height: h, data: box_down(&data, candidate.width, w, h, 2) })
}

/// Averages `ss`×`ss` blocks of a premultiplied image `src_w` pixels wide.
fn box_down(src: &[u8], src_w: u32, w: u32, h: u32, ss: u32) -> Vec<u8> {
    let (src_w, w, h, ss) = (src_w as usize, w as usize, h as usize, ss as usize);
    let mut out = vec![0u8; w * h * 4];
    let mut acc = vec![0u32; w * 4];
    let half = (ss * ss / 2) as u32;
    for y in 0..h {
        acc.iter_mut().for_each(|a| *a = 0);
        for sy in 0..ss {
            let row = &src[(y * ss + sy) * src_w * 4..][..src_w * 4];
            for (x, px) in row.chunks_exact(4).enumerate() {
                let a = &mut acc[(x / ss) * 4..][..4];
                for c in 0..4 {
                    a[c] += u32::from(px[c]);
                }
            }
        }
        for (o, a) in out[y * w * 4..][..w * 4].iter_mut().zip(&acc) {
            *o = ((a + half) / (ss * ss) as u32) as u8;
        }
    }
    out
}

/// Largest per-channel difference between two renders of the same size.
pub(crate) fn max_delta(a: &Raster, b: &Raster) -> Option<u8> {
    if a.width != b.width || a.height != b.height {
        return None;
    }
    Some(a.data.iter().zip(&b.data).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0))
}

/// Straight-alpha copy for the perceptual metric.
pub(crate) fn to_rgba(r: &Raster) -> RgbaImage {
    into_rgba(r.clone())
}

pub(super) fn into_rgba(mut raster: Raster) -> RgbaImage {
    unpremultiply(&mut raster.data);
    RgbaImage::from_raw(raster.width, raster.height, raster.data).expect("rendered RGBA pixmap")
}

fn unpremultiply(data: &mut [u8]) {
    for px in data.chunks_exact_mut(4) {
        let a = px[3];
        if a != 0 && a != 255 {
            for c in &mut px[..3] {
                *c = ((u16::from(*c) * 255 + u16::from(a) / 2) / u16::from(a)).min(255) as u8;
            }
        }
    }
}

/// A preview whose long edge is `edge` px, area-averaged from the smallest of `renders` (all of
/// one drawing, smallest first) that is at least that large, or else the largest.
pub(crate) fn preview(renders: &[&Raster], edge: u32) -> RgbaImage {
    let source = renders.iter().find(|r| r.width.max(r.height) >= edge).or(renders.last());
    source.map_or_else(|| RgbaImage::new(0, 0), |r| crate::preview::thumbnail(&to_rgba(r), edge))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The neighbourhood by definition, one channel of one pixel at a time.
    fn spread_by_definition(r: &Raster, pick: fn(u8, u8) -> u8) -> Vec<u8> {
        let (w, h) = (r.width as i64, r.height as i64);
        let at = |x: i64, y: i64, c: usize| {
            if (0..w).contains(&x) && (0..h).contains(&y) { r.data[((y * w + x) * 4) as usize + c] } else { 0 }
        };
        let mut out = vec![0; r.data.len()];
        for y in 0..h {
            for x in 0..w {
                for c in 0..4 {
                    let mut v = at(x, y, c);
                    for (dx, dy) in [(-1, -1), (0, -1), (1, -1), (-1, 0), (1, 0), (-1, 1), (0, 1), (1, 1)] {
                        v = pick(v, at(x + dx, y + dy, c));
                    }
                    out[((y * w + x) * 4) as usize + c] = v;
                }
            }
        }
        out
    }

    #[test]
    fn neighbourhood_matches_its_definition() {
        let mut seed = 0x2545_f491_u32;
        for (width, height) in [(1, 1), (1, 7), (7, 1), (2, 2), (13, 9), (64, 3)] {
            let data = (0..width * height * 4)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    (seed >> 24) as u8
                })
                .collect();
            let r = Raster { width, height, data };
            let n = Neighbourhood::of(&r);
            assert_eq!(n.min, spread_by_definition(&r, u8::min), "min {width}x{height}");
            assert_eq!(n.max, spread_by_definition(&r, u8::max), "max {width}x{height}");
        }
    }

    #[test]
    fn renders_and_compares() {
        let tree = parse(r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="20"><rect width="10" height="10" fill="red"/></svg>"#).unwrap();
        let (w, h) = dims(&tree, 64).unwrap();
        let r = render_into(&tree, w, h, false).unwrap();
        assert_eq!((r.width, r.height), (32, 64));
        assert_eq!(&r.data[..4], &[255, 0, 0, 255]);
        assert_eq!(r.data[(63 * 32) * 4 + 3], 0);
        assert_eq!(max_delta(&r, &r), Some(0));
        let (v, full) = Verification::render(&tree).unwrap();
        assert_eq!((v.image.width, v.image.height), (256, 512));
        assert_eq!((v.fine.width, v.fine.height), (512, 1024));
        assert_eq!((full.width, full.height), (1024, 2048));
        assert_eq!(&v.image.data[..4], &[255, 0, 0, 255]);
        let small = preview(&[&v.fine, &full], 16);
        assert_eq!(small.dimensions(), (8, 16));
        assert_eq!(small.get_pixel(4, 4).0, [255, 0, 0, 255]);
        assert_eq!(small.get_pixel(4, 12).0[3], 0);
        assert_eq!(preview(&[&v.fine, &full], 2000).dimensions(), (1000, 2000));
        assert_eq!(preview(&[&v.fine, &full], 4096).dimensions(), (1024, 2048));
    }

    #[test]
    fn registration_forgives_subpixel_moves_only() {
        let at = |x: f32, fill: &str| {
            let svg = format!(
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100"><rect x="{x}" y="20.3" width="50" height="50" fill="{fill}"/><path d="M10 90H90" stroke="#000" stroke-width=".3"/></svg>"##
            );
            Verification::render(&parse(&svg).unwrap()).unwrap().0
        };
        let reference = at(20.0, "#36c");
        let around = Neighbourhood::of(&reference.fine);
        let score = |v: &Verification| {
            let registered = register(&reference.fine, &around, &v.fine).unwrap();
            assert_eq!((registered.width, registered.height), (VERIFY_EDGE, VERIFY_EDGE));
            max_delta(&reference.image, &registered).unwrap()
        };
        // A hundredth of a pixel to the side: only antialiasing differs.
        assert!(max_delta(&reference.image, &at(20.002, "#36c").image).unwrap() > 0);
        assert!(score(&at(20.002, "#36c")) <= SAME);
        // Another color, or a move of several pixels, stays a difference.
        assert!(score(&at(20.0, "#37c")) >= 16);
        assert!(score(&at(20.0, "#3c6")) > 100);
        assert!(score(&at(23.0, "#36c")) > 100);
        // A hairline that vanishes is not explained by its neighbours.
        let without_line = Verification::render(
            &parse(r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100"><rect x="20" y="20.3" width="50" height="50" fill="#36c"/></svg>"##).unwrap(),
        )
        .unwrap()
        .0;
        assert!(score(&without_line) > 10);
    }

    /// A data URL holding an SVG document.
    fn embedded(svg: &str) -> String {
        let escaped =
            svg.replace('%', "%25").replace('#', "%23").replace('"', "%22").replace('<', "%3C").replace('>', "%3E");
        format!("data:image/svg+xml;utf8,{escaped}")
    }

    #[test]
    fn embedded_images_share_one_budget() {
        // Each instance of the image is an embedded document of 50,000 elements.
        let groups = "<g/>".repeat(50_000);
        let inner = format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="1">{groups}</svg>"#);
        let uses: String = (0..100).map(|_| r##"<use href="#i"/>"##).collect();
        let doc = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100"><image id="i" width="100" height="1" href="{}"/>{uses}</svg>"#,
            embedded(&inner)
        );
        assert!(Expansion::of(&dom::parse(&doc).unwrap().root).excess().is_none());
        assert_eq!(parse(&doc).unwrap_err(), "its embedded images are too large to render");
        // One instance is fine.
        let single = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100"><image width="100" height="1" href="{}"/></svg>"#,
            embedded(&inner)
        );
        assert!(parse(&single).is_ok());
    }

    #[test]
    fn deeply_nested_svg_images_are_left_out() {
        let mut svg =
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><rect width="10" height="10"/></svg>"#
                .to_owned();
        for _ in 0..4 {
            svg = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><image width="10" height="10" href="{}"/></svg>"#,
                embedded(&svg)
            );
        }
        fn depth(g: &usvg::Group) -> usize {
            let nested = |n: &usvg::Node| match n {
                usvg::Node::Image(i) => match i.kind() {
                    usvg::ImageKind::SVG(t) => 1 + depth(t.root()),
                    _ => 0,
                },
                usvg::Node::Group(g) => depth(g),
                _ => 0,
            };
            g.children().iter().map(nested).max().unwrap_or(0)
        }
        let depth = depth(parse(&svg).unwrap().root());
        assert_eq!(depth, MAX_EMBEDDED_DEPTH as usize);
    }
}
