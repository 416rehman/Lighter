//! A dry run of resvg's renderer that adds up the pixel buffers it would hold at once and the
//! pixels it would touch, so that documents whose render would exhaust memory or take minutes are
//! never rendered. resvg sizes group layers, pattern tiles, clip, mask and filter buffers from the
//! document without limits, and a failed allocation aborts the process.
//!
//! The walk follows resvg 0.51 (`render.rs`, `path.rs`, `clip.rs`, `mask.rs`, `image.rs`,
//! `filter.rs`): it must be revisited when resvg is upgraded.

use resvg::tiny_skia::{IntRect, IntSize, NonZeroRect, Rect, Transform};
use resvg::usvg;
use usvg::filtra_types::Primitive;

/// Pixel buffers one render may hold at once.
pub(crate) const MAX_BYTES: u64 = 768 * 1024 * 1024;
/// Pixel operations one render may do: tens of seconds at most.
pub(crate) const MAX_WORK: u64 = 6_000_000_000;
/// Work charged for any draw, however small: setup, edge building, compositing calls.
const DRAW_OVERHEAD: u64 = 256;
/// Nesting followed. resvg recurses per level too; deeper trees are refused.
const MAX_NESTING: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Excess {
    Memory,
    Work,
    Nesting,
}

impl Excess {
    pub(crate) fn reason(self) -> String {
        match self {
            Excess::Memory => format!("rendering it would need more than {} MiB", MAX_BYTES >> 20),
            Excess::Work => "rendering it would take too long".into(),
            Excess::Nesting => "it is nested too deeply to render".into(),
        }
    }
}

/// Checks that rendering `tree` with `transform` into a `width`×`height` pixmap stays within the
/// limits.
pub(crate) fn check(tree: &usvg::Tree, width: u32, height: u32, transform: Transform) -> Result<(), Excess> {
    let mut walk = Walk { work: 0, depth: 0 };
    let target = (width, height);
    let base = walk.hold(pixels(target).saturating_mul(4), 0)?;
    let Some(ctx) = Ctx::root(target) else { return Ok(()) };
    let peak = walk.nodes(tree.root(), &ctx, transform, target)?;
    walk.hold(base, peak).map(drop)
}

type Size = (u32, u32);
/// Bytes held at the peak of a call, beyond what was held when it started.
type Peak = Result<u64, Excess>;

fn pixels((w, h): Size) -> u64 {
    u64::from(w) * u64::from(h)
}

/// resvg's `render::Context`.
struct Ctx {
    max_bbox: IntRect,
    needed_bbox: IntRect,
}

impl Ctx {
    fn root((w, h): Size) -> Option<Ctx> {
        Some(Ctx { max_bbox: max_filter_bbox(w, h), needed_bbox: IntRect::from_xywh(0, 0, w, h)? })
    }
}

/// resvg's `max_filter_bbox`: filters may draw up to twice the canvas beyond each side.
fn max_filter_bbox(width: u32, height: u32) -> IntRect {
    IntRect::from_xywh(
        i32::try_from(width).unwrap_or(i32::MAX).saturating_mul(-2),
        i32::try_from(height).unwrap_or(i32::MAX).saturating_mul(-2),
        width.saturating_mul(5),
        height.saturating_mul(5),
    )
    .or_else(|| IntRect::from_ltrb(i32::MIN / 2, i32::MIN / 2, i32::MAX / 2, i32::MAX / 2))
    .unwrap_or_else(|| IntRect::from_xywh(0, 0, 1, 1).expect("a 1×1 rect is valid"))
}

fn fit_to_rect(r: IntRect, bounds: IntRect) -> Option<IntRect> {
    IntRect::from_ltrb(
        r.left().max(bounds.left()),
        r.top().max(bounds.top()),
        r.right().min(bounds.right()),
        r.bottom().min(bounds.bottom()),
    )
}

/// Pixels of `target` covered by `rect` drawn with `ts`.
fn covered(rect: Rect, ts: Transform, target: Size) -> u64 {
    let Some(r) = rect.transform(ts) else { return 0 };
    let clamp = |v: f32, max: u32| f64::from(v).clamp(0.0, f64::from(max));
    let w = clamp(r.right(), target.0) - clamp(r.left(), target.0);
    let h = clamp(r.bottom(), target.1) - clamp(r.top(), target.1);
    (w.ceil() * h.ceil()) as u64
}

struct Walk {
    work: u64,
    depth: usize,
}

impl Walk {
    fn spend(&mut self, units: u64) -> Result<(), Excess> {
        self.work = self.work.saturating_add(units);
        if self.work > MAX_WORK { Err(Excess::Work) } else { Ok(()) }
    }

    /// `own` bytes held while a nested call peaks at `inner` more.
    fn hold(&self, own: u64, inner: u64) -> Peak {
        let total = own.saturating_add(inner);
        if total > MAX_BYTES { Err(Excess::Memory) } else { Ok(total) }
    }

    fn enter(&mut self) -> Result<(), Excess> {
        self.depth += 1;
        if self.depth > MAX_NESTING { Err(Excess::Nesting) } else { Ok(()) }
    }

    fn nodes(&mut self, parent: &usvg::Group, ctx: &Ctx, ts: Transform, target: Size) -> Peak {
        self.enter()?;
        let mut peak = 0;
        for node in parent.children() {
            self.spend(DRAW_OVERHEAD)?;
            let p = match node {
                usvg::Node::Group(g) => self.group(g, ctx, ts, target)?,
                usvg::Node::Path(p) => self.path(p, ctx, ts, target)?,
                usvg::Node::Image(i) => self.image(i, ts, target)?,
                usvg::Node::Text(t) => self.group(t.flattened(), ctx, ts, target)?,
            };
            peak = peak.max(p);
        }
        self.depth -= 1;
        Ok(peak)
    }

    /// resvg's `render_group`.
    fn group(&mut self, g: &usvg::Group, ctx: &Ctx, ts: Transform, target: Size) -> Peak {
        let ts = ts.pre_concat(g.transform());
        if !g.should_isolate() {
            return self.nodes(g, ctx, ts, target);
        }
        let rest = if g.filters().is_empty() {
            Transform::identity()
        } else {
            let sx = ts.sx.hypot(ts.ky);
            let sy = ts.kx.hypot(ts.sy);
            Transform::from_row(ts.sx / sx, ts.ky / sx, ts.kx / sy, ts.sy / sy, 0.0, 0.0)
        };
        let Some(inv_rest) = rest.invert() else { return Ok(0) };
        let bbox = |r: IntRect| r.to_rect().transform(inv_rest).and_then(|r| r.round_out());
        let (Some(max_bbox), Some(needed_bbox)) = (bbox(ctx.max_bbox), bbox(ctx.needed_bbox)) else { return Ok(0) };
        let Some(bbox) = g.layer_bounding_box().and_then(|b| b.transform(inv_rest.pre_concat(ts))) else {
            return Ok(0);
        };
        let layer_ctx = Ctx { max_bbox, needed_bbox };
        let Some(ibbox) = layer_rect(bbox, !g.filters().is_empty(), &layer_ctx) else { return Ok(0) };
        let peak = self.layer(g, &layer_ctx, inv_rest.pre_concat(ts), ibbox)?;
        // Compositing the layer onto the target.
        self.spend(pixels((ibbox.width(), ibbox.height())))?;
        Ok(peak)
    }

    /// resvg's `render_layer`, from the point where the layer's size is known.
    fn layer(&mut self, g: &usvg::Group, ctx: &Ctx, ts: Transform, ibbox: IntRect) -> Peak {
        let size = (ibbox.width(), ibbox.height());
        let own = self.hold(pixels(size).saturating_mul(4), 0)?;
        let (Some(max_bbox), Some(needed_bbox)) =
            (ctx.max_bbox.translate(-ibbox.x(), -ibbox.y()), IntRect::from_xywh(0, 0, size.0, size.1))
        else {
            return Ok(0);
        };
        let ctx = Ctx { max_bbox, needed_bbox };
        let ts = Transform::from_translate(-(ibbox.x() as f32), -(ibbox.y() as f32)).pre_concat(ts);
        self.spend(pixels(size))?;
        let mut inner = self.nodes(g, &ctx, ts, size)?;
        for filter in g.filters() {
            inner = inner.max(self.filter(filter, ts, size)?);
        }
        if let Some(clip) = g.clip_path() {
            inner = inner.max(self.clip(clip, ts, size)?);
        }
        if let Some(mask) = g.mask() {
            inner = inner.max(self.mask(mask, &ctx, ts, size)?);
        }
        self.hold(own, inner)
    }

    /// resvg's `path::render`.
    fn path(&mut self, p: &usvg::Path, ctx: &Ctx, ts: Transform, target: Size) -> Peak {
        if !p.is_visible() {
            return Ok(0);
        }
        let fill = self.fill(p, ctx, ts, target)?;
        let Some(stroke) = p.stroke() else { return Ok(fill) };
        let mut peak = fill;
        if let usvg::Paint::Pattern(pattern) = stroke.paint() {
            peak = peak.max(self.pattern(pattern, ctx, ts)?);
        }
        let points = p.data().points();
        // Dashes split the outline into pieces (tiny-skia stops at a million per path).
        let pieces = match stroke.dasharray() {
            Some(dashes) => {
                let period: f32 = dashes.iter().sum();
                let length: f32 = points.windows(2).map(|w| w[0].distance(w[1])).sum();
                if period > 0.0 { (length / period).min(1e6) as u64 * 4 } else { 0 }
            }
            None => 0,
        };
        let bounds = p.stroke_bounding_box().unwrap_or_else(|| p.data().bounds());
        self.spend((points.len() as u64 * 4).saturating_add(pieces).saturating_add(covered(bounds, ts, target)))?;
        Ok(peak)
    }

    fn fill(&mut self, p: &usvg::Path, ctx: &Ctx, ts: Transform, target: Size) -> Peak {
        let Some(fill) = p.fill() else { return Ok(0) };
        let bounds = p.data().bounds();
        if bounds.width() == 0.0 || bounds.height() == 0.0 {
            return Ok(0);
        }
        let peak = match fill.paint() {
            usvg::Paint::Pattern(pattern) => self.pattern(pattern, ctx, ts)?,
            _ => 0,
        };
        self.spend((p.data().points().len() as u64).saturating_add(covered(bounds, ts, target)))?;
        Ok(peak)
    }

    /// resvg's `render_pattern_pixmap`: one tile, rendered again for every path painted with it.
    fn pattern(&mut self, pattern: &usvg::Pattern, ctx: &Ctx, ts: Transform) -> Peak {
        let (sx, sy) = ts.pre_concat(pattern.transform()).get_scale();
        let rect = pattern.rect();
        let Some(size) = IntSize::from_wh((rect.width() * sx).round() as u32, (rect.height() * sy).round() as u32)
        else {
            return Ok(0);
        };
        let size = (size.width(), size.height());
        let own = self.hold(pixels(size).saturating_mul(4), 0)?;
        self.spend(pixels(size))?;
        let Some(needed_bbox) = IntRect::from_xywh(0, 0, size.0, size.1) else { return Ok(0) };
        let ctx = Ctx { max_bbox: ctx.max_bbox, needed_bbox };
        let ts = Transform::from_scale(size.0 as f32 / rect.width(), size.1 as f32 / rect.height());
        let inner = self.nodes(pattern.root(), &ctx, ts, size)?;
        self.hold(own, inner)
    }

    /// resvg's `image::render`.
    fn image(&mut self, image: &usvg::Image, ts: Transform, target: Size) -> Peak {
        if !image.is_visible() {
            return Ok(0);
        }
        match image.kind() {
            usvg::ImageKind::SVG(tree) => {
                let own = self.hold(pixels(target).saturating_mul(4), 0)?;
                self.spend(pixels(target).saturating_mul(2))?;
                let Some(ctx) = Ctx::root(target) else { return Ok(0) };
                let inner = self.nodes(tree.root(), &ctx, ts, target)?;
                self.hold(own, inner)
            }
            _ => {
                // Decoded on every draw; the decoder's frame and the converted copy coexist.
                let size = image.size();
                let decoded = (f64::from(size.width()) * f64::from(size.height())) as u64;
                let own = self.hold(decoded.saturating_mul(8), 0)?;
                let drawn = size.to_rect(0.0, 0.0).map_or(0, |r| covered(r, ts, target));
                self.spend(decoded.saturating_mul(2).saturating_add(drawn))?;
                Ok(own)
            }
        }
    }

    /// resvg's `clip::apply`.
    fn clip(&mut self, clip: &usvg::ClipPath, ts: Transform, size: Size) -> Peak {
        let own = self.hold(pixels(size).saturating_mul(4), 0)?;
        self.spend(pixels(size).saturating_mul(3))?;
        let children = self.clip_children(clip.root(), ts.pre_concat(clip.transform()), size)?;
        let nested = match clip.clip_path() {
            Some(c) => self.clip(c, ts, size)?,
            None => 0,
        };
        // The coverage mask, one byte per pixel, made once the clip is drawn.
        self.hold(own, children.max(nested).max(pixels(size)))
    }

    /// resvg's `clip::draw_children`.
    fn clip_children(&mut self, parent: &usvg::Group, ts: Transform, size: Size) -> Peak {
        // resvg passes a dummy context: clip paths never use it.
        let Some(unit) = IntRect::from_xywh(0, 0, 1, 1) else { return Ok(0) };
        let ctx = Ctx { max_bbox: unit, needed_bbox: unit };
        self.enter()?;
        let mut peak = 0;
        for child in parent.children() {
            self.spend(DRAW_OVERHEAD)?;
            let p = match child {
                usvg::Node::Path(p) if p.is_visible() => self.fill(p, &ctx, ts, size)?,
                usvg::Node::Text(t) => self.clip_children(t.flattened(), ts, size)?,
                usvg::Node::Group(g) => {
                    let ts = ts.pre_concat(g.transform());
                    match g.clip_path() {
                        Some(clip) => {
                            let own = self.hold(pixels(size).saturating_mul(4), 0)?;
                            self.spend(pixels(size).saturating_mul(2))?;
                            let inner = self.clip_children(g, ts, size)?.max(self.clip(clip, ts, size)?);
                            self.hold(own, inner)?
                        }
                        None => self.clip_children(g, ts, size)?,
                    }
                }
                _ => 0,
            };
            peak = peak.max(p);
        }
        self.depth -= 1;
        Ok(peak)
    }

    /// resvg's `mask::apply`.
    fn mask(&mut self, mask: &usvg::Mask, ctx: &Ctx, ts: Transform, size: Size) -> Peak {
        self.spend(pixels(size))?;
        if mask.root().children().is_empty() {
            return Ok(0);
        }
        let own = self.hold(pixels(size).saturating_mul(4), 0)?;
        self.spend(pixels(size).saturating_mul(3))?;
        // The region's coverage, one byte per pixel, is held while the content is drawn.
        let content = pixels(size).saturating_add(self.nodes(mask.root(), ctx, ts, size)?);
        let nested = match mask.mask() {
            Some(m) => self.mask(m, ctx, ts, size)?,
            None => 0,
        };
        self.hold(own, content.max(nested).max(pixels(size)))
    }

    /// resvg's `filter::apply`, with the buffers filtra plans for it.
    fn filter(&mut self, filter: &usvg::filter::Filter, ts: Transform, size: Size) -> Peak {
        let (sx, sy) = ts.get_scale();
        let graph: &usvg::filtra_types::Filter<usvg::Group> = filter;
        let plan = filtra::Plan::new(graph, filtra::Transform::new(sx, sy, ts.tx, ts.ty), size.0, size.1);
        let buffers = (plan.buffer_count() as u64).saturating_mul(plan.buffer_size()).saturating_mul(4);
        // Some kernels (morphology) keep a full-size scratch copy besides the planned buffers.
        let own = self.hold(buffers.saturating_add(pixels(size).saturating_mul(4)), 0)?;
        let area = pixels(size);
        let mut inner = 0;
        for node in graph.nodes() {
            let passes = match &node.primitive {
                Primitive::ConvolveMatrix(c) => c.kernel.len() as u64,
                Primitive::Turbulence(t) => 4 * t.num_octaves.clamp(1, 24) as u64,
                Primitive::GaussianBlur(_) | Primitive::DropShadow(_) => 8,
                Primitive::Image(root) => {
                    let Some(bbox) = IntRect::from_xywh(0, 0, size.0, size.1) else { continue };
                    let ctx = Ctx { max_bbox: bbox, needed_bbox: bbox };
                    inner = inner.max(self.nodes(root, &ctx, Transform::from_scale(sx, sy), size)?);
                    1
                }
                _ => 2,
            };
            self.spend(area.saturating_mul(passes).saturating_add(DRAW_OVERHEAD))?;
        }
        self.hold(own, inner)
    }
}

/// resvg's layer rectangle for an isolated group whose bounding box on the target is `bbox`.
fn layer_rect(bbox: NonZeroRect, filtered: bool, ctx: &Ctx) -> Option<IntRect> {
    if filtered {
        let r = IntRect::from_xywh(
            bbox.x().floor() as i32,
            bbox.y().floor() as i32,
            bbox.width().ceil().max(1.0) as u32,
            bbox.height().ceil().max(1.0) as u32,
        )?;
        fit_to_rect(r, ctx.max_bbox)
    } else {
        // Two pixels of margin on each side for antialiasing.
        let r = IntRect::from_xywh(
            (bbox.x().floor() as i32).checked_sub(2)?,
            (bbox.y().floor() as i32).checked_sub(2)?,
            (bbox.width().ceil() as u32).checked_add(4)?,
            (bbox.height().ceil() as u32).checked_add(4)?,
        )?;
        fit_to_rect(r, ctx.needed_bbox)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checks a render of `svg` at the verification resolution (2048 px long edge).
    fn check_svg(svg: &str) -> Result<(), Excess> {
        let tree = super::super::render::parse(svg).unwrap();
        let size = tree.size();
        let scale = 2048.0 / size.width().max(size.height());
        let (w, h) = ((size.width() * scale).round() as u32, (size.height() * scale).round() as u32);
        check(&tree, w, h, Transform::from_scale(scale, scale))
    }

    #[test]
    fn ordinary_drawings_pass() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100">
            <defs>
              <filter id="shadow" x="-20%" y="-20%" width="140%" height="140%"><feGaussianBlur in="SourceAlpha" stdDeviation="2"/><feOffset dx="1" dy="1"/><feMerge><feMergeNode/><feMergeNode in="SourceGraphic"/></feMerge></filter>
              <pattern id="dots" width="4" height="4" patternUnits="userSpaceOnUse"><circle cx="2" cy="2" r="1"/></pattern>
              <clipPath id="clip"><circle cx="50" cy="50" r="40"/></clipPath>
              <mask id="mask"><rect width="100" height="100" fill="#fff" opacity=".5"/></mask>
            </defs>
            <g filter="url(#shadow)"><rect x="5" y="5" width="90" height="90" fill="url(#dots)"/></g>
            <g clip-path="url(#clip)" mask="url(#mask)" opacity=".8"><text x="10" y="50" font-size="20">Hello</text></g>
            <path d="M0 0L100 100" stroke="#000" stroke-dasharray="1 1"/>
        </svg>"##;
        assert_eq!(check_svg(svg), Ok(()));
    }

    #[test]
    fn huge_pattern_tiles_are_refused() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><pattern id="p" width="1" height="1" patternUnits="userSpaceOnUse" patternTransform="scale(100000)"><rect width="1" height="1"/></pattern><rect width="10" height="10" fill="url(#p)"/></svg>"##;
        assert_eq!(check_svg(svg), Err(Excess::Memory));
    }

    #[test]
    fn huge_filter_regions_are_refused() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><filter id="f" x="-5000%" y="-5000%" width="10000%" height="10000%"><feGaussianBlur stdDeviation="1"/><feOffset dx="1"/><feMorphology radius="2"/></filter><rect width="10" height="10" filter="url(#f)"/></svg>"##;
        assert_eq!(check_svg(svg), Err(Excess::Memory));
    }

    #[test]
    fn repeated_pattern_renders_are_refused() {
        let paths: String = (0..100).map(|_| r#"<rect width="10" height="10"/>"#).collect();
        let fills: String = (0..3000).map(|_| r##"<rect width="10" height="10" fill="url(#p)"/>"##).collect();
        let svg = format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><pattern id="p" width="10" height="10" patternUnits="userSpaceOnUse">{paths}</pattern>{fills}</svg>"##
        );
        assert_eq!(check_svg(&svg), Err(Excess::Work));
    }

    #[test]
    fn nested_layers_add_up() {
        // Every level isolates a layer the size of the canvas, all held at once.
        let depth = 60;
        let mut svg = String::from(r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10">"#);
        svg.push_str(&r#"<g opacity=".99"><rect width="10" height="10" fill="red"/>"#.repeat(depth));
        svg.push_str(&"</g>".repeat(depth));
        svg.push_str("</svg>");
        assert_eq!(check_svg(&svg), Err(Excess::Memory));
    }
}
