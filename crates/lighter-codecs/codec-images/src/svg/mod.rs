//! SVG and SVGZ optimization (usvg + a Rust SVGO-style pass). Owned by the SVG workstream.
//!
//! The document is parsed into a small mutable tree, optimized by structural passes (metadata,
//! styles, defaults, unused definitions, groups, ids) and geometry passes (numbers rounded to
//! `PRECISION` relative to the canvas, shapes turned into paths, transforms applied, path data
//! minimized and optionally simplified), and written back minified. Every candidate is rendered
//! with resvg and compared with the original before it is accepted, falling back to safer
//! settings when the comparison fails.

mod analyze;
mod attrs;
mod color;
mod cost;
mod css;
mod dom;
mod encoding;
mod entities;
mod expand;
mod geometry;
mod gzip;
mod ids;
mod merge;
mod number;
mod optimize;
mod path;
mod props;
mod render;
mod sniff;
mod transform;
mod write;

#[cfg(test)]
mod tests;

use std::borrow::Cow;
use std::io;
use std::sync::OnceLock;

use lighter_plugin_sdk::common::{Intensity, MetadataMode, OutputMode, SSIMULACRA2_FLOOR};
use lighter_plugin_sdk::{
    CodecError, CodecPlugin, InputSource, OutputMeta, ParamDef, ParamKind, Preview, ProgressSink, ResolvedConfig,
    SandboxHost, groups,
};
use resvg::usvg;

use crate::{FormatChoice, limits, preview, resize};
use analyze::Facts;
use expand::Expansion;
use optimize::Settings;

/// Decimal places kept, relative to a 100-unit canvas (more for small canvases, fewer for big).
pub const PRECISION: ParamDef = ParamDef::new(
    "precision",
    "PRECISION",
    ParamKind::Number { min: 0.0, max: 6.0, step: 1.0, default: 2.0, unit: "" },
)
.with_help("Controls how Lighter rounds SVG coordinates. On a 100-unit drawing, 2 rounds 12.3456 to 12.35. Higher values preserve finer details.");

/// Whether path geometry may be simplified within the precision.
pub const PATHS: ParamDef =
    ParamDef::new("paths", "PATHS", ParamKind::Enum { options: &["Simplify", "Keep"], default_idx: 0 }).with_help(
        "Paths are the lines and curves in an SVG. Simplify removes unnecessary points within the chosen precision. Keep preserves the segments and rewrites their commands more compactly.",
    );

const SCHEMA: &[ParamDef] = &[PRECISION, PATHS];

/// Largest SVG accepted (decompressed).
const MAX_INPUT: u64 = 128 * 1024 * 1024;
/// Largest total text DTD entities may expand to.
const MAX_ENTITY_EXPANSION: usize = 16 * 1024 * 1024;
/// Above this size gzip uses the fast deflater instead of Zopfli.
const ZOPFLI_MAX_INPUT: usize = 8 * 1024 * 1024;
/// Perceptual floors by intensity.
const BALANCED_FLOOR: f32 = 90.0;
const AGGRESSIVE_FLOOR: f32 = 80.0;

/// The SVG/SVGZ codec.
#[derive(Debug, Default, Clone, Copy)]
pub struct SvgCodec;

pub static SVG: SvgCodec = SvgCodec;

#[cfg(not(all(feature = "compact", not(feature = "engine-native"))))]
lighter_registry::inventory::submit! { lighter_registry::BuiltinCodec(&SVG) }

/// The compact CLI uses the same sniffing rules and schema without linking the renderer.
pub fn confidence(header: &[u8]) -> u8 {
    sniff::sniff(header)
}

pub fn schema() -> &'static [ParamDef] {
    SCHEMA
}

impl CodecPlugin for SvgCodec {
    fn id(&self) -> &'static str {
        "svg"
    }
    fn group_id(&self) -> &'static str {
        groups::IMAGES
    }
    fn sniff(&self, header: &[u8]) -> u8 {
        sniff::sniff(header)
    }
    fn config_schema(&self) -> &'static [ParamDef] {
        SCHEMA
    }
    fn compress(
        &self,
        input: &InputSource,
        config: &ResolvedConfig,
        sink: &dyn ProgressSink,
    ) -> Result<OutputMeta, CodecError> {
        compress(input, config, sink)
    }
    fn display_name(&self) -> &'static str {
        "SVG"
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["svg", "svgz"]
    }
    fn sandbox_host(&self) -> SandboxHost {
        SandboxHost::InProcess
    }
    fn supports_quality_search(&self) -> bool {
        true
    }
}

/// What the user asked for, resolved.
#[derive(Debug, Clone, Copy)]
struct Plan {
    intensity: Intensity,
    precision: u8,
    simplify: bool,
    strip: bool,
    /// Lowest acceptable SSIMULACRA2 score; `None` demands an identical render.
    floor: Option<f32>,
}

impl Plan {
    fn from_config(config: &ResolvedConfig) -> Plan {
        let mut intensity = config.intensity();
        let mut precision = config.number(&PRECISION).round().clamp(0.0, 6.0) as u8;
        let quality = config.quality_override();
        if let Some(q) = quality {
            precision = (f64::from(precision) * q / 100.0).round().clamp(0.0, 6.0) as u8;
            if intensity == Intensity::Lossless {
                intensity = Intensity::Balanced;
            }
        }
        let floor = match (quality, intensity) {
            (Some(_), _) => Some(SSIMULACRA2_FLOOR),
            (None, Intensity::Lossless) => None,
            (None, Intensity::Balanced) => Some(BALANCED_FLOOR),
            (None, Intensity::Aggressive) => Some(AGGRESSIVE_FLOOR),
        };
        Plan {
            intensity,
            precision,
            simplify: config.enum_index(&PATHS) == 0,
            strip: config.metadata() == MetadataMode::Strip,
            floor,
        }
    }

    fn lossless(&self) -> Settings {
        Settings { strip_metadata: self.strip, ..Settings::LOSSLESS }
    }

    /// Settings to try: the requested level first, then safer fallbacks, and last those that keep
    /// geometry exact (with paths merged, then without).
    fn ladder(&self) -> (Vec<Settings>, Vec<Settings>) {
        let lossless = self.lossless();
        let (simplify, strip_title_desc) = match self.intensity {
            Intensity::Lossless => (None, false),
            Intensity::Balanced => (Some(1.0), false),
            Intensity::Aggressive => (Some(2.0), self.strip),
        };
        let exact = Settings { strip_title_desc, ..lossless };
        let exact_rungs = vec![exact, Settings { merge_paths: false, ..exact }];
        let Some(simplify) = simplify else { return (Vec::new(), exact_rungs) };
        let lossy = vec![
            Settings {
                precision: Some(self.precision),
                simplify: self.simplify.then_some(simplify),
                strip_metadata: self.strip,
                ..exact
            },
            Settings { precision: Some(self.precision + 1), ..exact },
        ];
        (lossy, exact_rungs)
    }
}

fn check_cancel(sink: &dyn ProgressSink) -> Result<(), CodecError> {
    if sink.is_cancelled() { Err(CodecError::Cancelled) } else { Ok(()) }
}

/// The original's render, the yardstick for every candidate.
struct Reference {
    tree_size: (f32, f32),
    render: render::Verification,
    /// Built on first use: candidates that render identically, or that must, never need it.
    around: OnceLock<render::Neighbourhood>,
}

impl Reference {
    /// The reference, and the full-resolution render it was averaged from (for the preview).
    fn build(tree: &usvg::Tree) -> Result<(Reference, render::Raster), String> {
        let (render, full) = render::Verification::render(tree)?;
        Ok((Reference { tree_size: render::size(tree), render, around: OnceLock::new() }, full))
    }

    /// Scores a candidate: 100 for an identical render, else the SSIMULACRA2 of what differs
    /// beyond where antialiasing put edges (the renderer quantizes coverage, so a move of a
    /// hundredth of a pixel flips whole rows of edge pixels, which the metric punishes as hard
    /// as a visible change). `None` when it cannot pass: it does not parse, has another size,
    /// differs when identity is required, or scores below `floor`.
    fn score(&self, text: &str, exact: bool, floor: f32) -> Option<f32> {
        let tree = render::parse(text).ok()?;
        let (w, h) = render::size(&tree);
        let tolerance = 1e-3 * self.tree_size.0.max(self.tree_size.1);
        if (w - self.tree_size.0).abs() > tolerance || (h - self.tree_size.1).abs() > tolerance {
            return None;
        }
        let (candidate, _) = render::Verification::render(&tree).ok()?;
        if render::max_delta(&self.render.image, &candidate.image)? <= render::SAME {
            return Some(100.0);
        }
        if exact {
            return None;
        }
        let around = self.around.get_or_init(|| render::Neighbourhood::of(&self.render.fine));
        let registered = render::register(&self.render.fine, around, &candidate.fine)?;
        if render::max_delta(&self.render.image, &registered)? <= render::SAME {
            return Some(100.0);
        }
        let score = crate::quality::ssimulacra2(&render::to_rgba(&self.render.image), &render::to_rgba(&registered));
        (score >= floor).then_some(score)
    }
}

/// One optimized document.
struct Candidate {
    text: String,
    /// What gets rendered when it differs from `text` (documents without the SVG namespace).
    render_text: Option<String>,
    /// Built without any lossy step: must render identically.
    exact: bool,
}

fn build_candidate(doc: &dom::Document<'_>, settings: &Settings) -> Candidate {
    let mut d = doc.clone();
    optimize::optimize(&mut d, settings);
    let text = write::write(&d, &write::WriteOptions { inject_svg_ns: false });
    let render_text = d.implicit_svg_ns.then(|| write::write(&d, &write::WriteOptions { inject_svg_ns: true }));
    Candidate { text, render_text, exact: settings.precision.is_none() && settings.simplify.is_none() }
}

/// The usvg-normalized document (styles resolved into attributes, structure flattened), for
/// Aggressive, when the document has nothing usvg would drop or change in meaning.
fn normalized_candidate(doc: &dom::Document<'_>, tree: &usvg::Tree, settings: &Settings) -> Option<Candidate> {
    let facts = Facts::collect(doc);
    let root = &doc.root;
    let percent = |n: &str| root.attr(n).is_some_and(|v| v.trim_end().ends_with('%'));
    let eligible = !facts.has_script
        && !facts.has_animation
        && !facts.has_links
        && !facts.has_switch
        && !facts.has_conditional
        && !facts.has_foreign_object
        && !facts.has_symbol_or_view
        && !facts.has_text
        && !facts.has_aria
        && !facts.css.opaque
        && !facts.css.conditional
        && !facts.css.dynamic
        && !percent("width")
        && !percent("height")
        && !root.has_attr("preserveAspectRatio")
        && !doc.implicit_svg_ns;
    if !eligible {
        return None;
    }
    let options = usvg::WriteOptions {
        id_prefix: None,
        preserve_text: true,
        coordinates_precision: 8,
        transforms_precision: 8,
        use_single_quote: false,
        indent: usvg::Indent::None,
        attributes_indent: usvg::Indent::None,
    };
    let normalized = tree.to_string(&options);
    let mut out = dom::parse(&normalized).ok()?;
    // usvg writes a fixed pixel size; keep the original's sizing so layout does not change.
    let (w, h) = render::size(tree);
    // The shortest decimal that reads back as the same f32.
    let fmt = |v: f32| number::format(v.to_string().parse::<f64>().unwrap_or(f64::from(v)), number::Syntax::Plain);
    out.root.set_attr("viewBox", format!("0 0 {} {}", fmt(w), fmt(h)));
    for name in ["width", "height"] {
        match root.attr(name) {
            Some(v) => out.root.set_attr(name, v.to_owned()),
            None => {
                out.root.remove_attr(name);
            }
        }
    }
    optimize::optimize(&mut out, settings);
    let text = write::write(&out, &write::WriteOptions { inject_svg_ns: false });
    Some(Candidate { text, render_text: None, exact: false })
}

fn read_input<'i>(input: &'i InputSource) -> Result<Cow<'i, [u8]>, CodecError> {
    input.read_all(MAX_INPUT).map_err(|e| match e.kind() {
        io::ErrorKind::OutOfMemory => {
            CodecError::LimitExceeded(format!("SVG files over {} MiB are not optimized", MAX_INPUT >> 20))
        }
        _ => CodecError::Io(e.to_string()),
    })
}

/// Rasterize an SVG result for inspection, with the same resource limits as verification.
pub fn decode_for_display(raw: &[u8], edge: u32) -> Result<image::RgbaImage, CodecError> {
    if raw.len() as u64 > MAX_INPUT {
        return Err(CodecError::LimitExceeded("SVG exceeds the display input limit".into()));
    }
    let xml = if raw.starts_with(&gzip::MAGIC) {
        Cow::Owned(gzip::decompress(raw, MAX_INPUT as usize)?)
    } else {
        Cow::Borrowed(raw)
    };
    let text = encoding::decode(&xml)?;
    entities::check(&text, MAX_ENTITY_EXPANSION)?;
    let doc = dom::parse(&text)?;
    if let Some(reason) = Expansion::of(&doc.root).excess() {
        return Err(CodecError::LimitExceeded(reason));
    }
    let xml = if doc.implicit_svg_ns {
        Cow::Owned(write::write(&doc, &write::WriteOptions { inject_svg_ns: true }))
    } else {
        Cow::Borrowed(text.as_ref())
    };
    let tree = render::parse(&xml).map_err(CodecError::Other)?;
    let (reference, full) = render::Verification::render(&tree).map_err(CodecError::Other)?;
    Ok(render::preview(&[&reference.fine, &full], edge.clamp(1, 2048)))
}

/// Render directly into the requested viewport, keeping the same resource limits as verification.
fn rasterize(text: &str, config: &ResolvedConfig, sink: &dyn ProgressSink) -> Result<OutputMeta, CodecError> {
    if config.output_mode() == OutputMode::Overwrite {
        return Err(CodecError::Unsupported(
            "Rasterizing flattens vector artwork. Choose Beside to keep the SVG.".into(),
        ));
    }
    let tree = render::parse(text).map_err(CodecError::Unsupported)?;
    let (w, h) = render::size(&tree);
    let size = (w.round().max(1.0) as u32, h.round().max(1.0) as u32);
    let edit = resize::Request::read(config).plan(size);
    let (w, h) = edit.map_or(size, |plan| plan.size);
    let (w, h) = config.scale_override().map_or((w, h), |s| resize::scaled_size(w, h, s));
    limits::check_dimensions(w, h)?;
    let gif = FormatChoice::from_config(config) == FormatChoice::Gif;
    limits::check_memory(w, h, if gif { 32 } else { 16 })?;
    check_cancel(sink)?;
    sink.progress(25);
    let raster =
        render::render_into(&tree, w, h, edit.is_some_and(|plan| plan.crop)).map_err(CodecError::LimitExceeded)?;
    check_cancel(sink)?;
    let image = render::into_rgba(raster);
    preview::emit(sink, &image, 1, config.preview_long_edge());
    sink.progress(75);
    let choice = FormatChoice::from_config(config);
    let mut out = if choice == FormatChoice::Gif {
        let pic = crate::raster::Picture::still(image, crate::meta::Metadata::new());
        let result = crate::gif_export::encode(&pic, config, |_| check_cancel(sink))?;
        let mut out = OutputMeta::bytes(result.data, "gif").with_ssimulacra2(result.score);
        for note in result.notes {
            out = out.with_note(note);
        }
        out
    } else if choice == FormatChoice::Pdf {
        OutputMeta::bytes(crate::pdf_export::encode_rgba(&image)?, "pdf")
    } else {
        OutputMeta::bytes(png_bytes(&image)?, "png")
    }
    .with_dimensions(w, h);
    check_cancel(sink)?;
    out.transformed = true;
    sink.progress(100);
    Ok(out)
}

fn png_bytes(image: &image::RgbaImage) -> Result<Vec<u8>, CodecError> {
    let (w, h) = image.dimensions();
    let mut data = Vec::new();
    let mut encoder = png::Encoder::new(&mut data, w, h);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .and_then(|mut writer| writer.write_image_data(image.as_raw()))
        .map_err(|e| CodecError::Other(format!("Could not write PNG. {e}")))?;
    Ok(data)
}

fn compress(input: &InputSource, config: &ResolvedConfig, sink: &dyn ProgressSink) -> Result<OutputMeta, CodecError> {
    let raw = read_input(input)?;
    let gzipped = raw.starts_with(&gzip::MAGIC);
    let xml: Cow<'_, [u8]> =
        if gzipped { Cow::Owned(gzip::decompress(&raw, MAX_INPUT as usize)?) } else { Cow::Borrowed(&raw) };
    let text = encoding::decode(&xml)?;
    entities::check(&text, MAX_ENTITY_EXPANSION)?;
    let doc = dom::parse(&text)?;
    check_cancel(sink)?;
    sink.progress(10);

    let choice = FormatChoice::from_config(config);
    let raster = matches!(choice, FormatChoice::Png | FormatChoice::Gif | FormatChoice::Pdf);
    let plan = Plan::from_config(config);
    let ext = match input.extension().to_ascii_lowercase().as_str() {
        e @ ("svg" | "svgz") => e.to_owned(),
        _ if gzipped => "svgz".to_owned(),
        _ => "svg".to_owned(),
    };

    // Render the original once: the yardstick for candidates and the preview.
    let mut unverified: Option<String> = None;
    let mut reference: Option<(usvg::Tree, Reference)> = None;
    let expansion = Expansion::of(&doc.root);
    if let Some(reason) = expansion.excess() {
        if raster {
            return Err(CodecError::LimitExceeded(reason));
        }
        unverified = Some(reason);
    } else {
        let reference_text: Cow<'_, str> = if doc.implicit_svg_ns {
            Cow::Owned(write::write(&doc, &write::WriteOptions { inject_svg_ns: true }))
        } else {
            Cow::Borrowed(&text)
        };
        if raster {
            return rasterize(&reference_text, config, sink);
        }
        match render::parse(&reference_text).and_then(|t| Reference::build(&t).map(|(r, full)| (t, r, full))) {
            Ok((tree, r, full)) => {
                if let Some(edge) = config.preview_long_edge() {
                    let image = render::preview(&[&r.render.fine, &full], edge);
                    sink.preview(Preview::Rgba {
                        width: image.width(),
                        height: image.height(),
                        pixels: image.as_raw(),
                    });
                }
                reference = Some((tree, r));
            }
            Err(reason) => unverified = Some(reason),
        }
    }
    check_cancel(sink)?;
    sink.progress(25);

    // Without a reference render only exact structural cleanup is safe.
    let (lossy_rungs, exact_rungs) = if reference.is_some() {
        plan.ladder()
    } else {
        (Vec::new(), vec![Settings { merge_paths: false, ..plan.lossless() }])
    };
    let mut candidates: Vec<Candidate> = Vec::with_capacity(lossy_rungs.len() + 1);
    // usvg writes every `<use>` instance out in full: worth trying only when few are expanded.
    if plan.intensity == Intensity::Aggressive
        && expansion.bytes <= 2 * text.len() as u64
        && let (Some((tree, _)), Some(first)) = (&reference, lossy_rungs.first())
        && let Some(c) = normalized_candidate(&doc, tree, first)
    {
        candidates.push(c);
    }
    for settings in &lossy_rungs {
        candidates.push(build_candidate(&doc, settings));
        check_cancel(sink)?;
    }
    candidates.sort_by_key(|c| c.text.len());
    candidates.dedup_by(|a, b| a.text == b.text);
    sink.progress(40);

    let verify = Verify { reference: reference.as_ref().map(|(_, r)| r), plan: &plan, limit: xml.len(), sink };
    let mut chosen = verify.smallest_passing(candidates, 40, 80)?;
    // The exact rungs only matter when every lossy one failed: they are never smaller.
    for settings in &exact_rungs {
        if chosen.is_some() {
            break;
        }
        chosen = verify.smallest_passing(vec![build_candidate(&doc, settings)], 80, 90)?;
    }
    sink.progress(90);

    let body: &[u8] = chosen.as_ref().map_or(&xml, |(t, _)| t.as_bytes());
    let data = if gzipped { gzip_body(body, plan.intensity)? } else { body.to_vec() };
    sink.progress(100);

    let mut meta = OutputMeta::bytes(data, ext);
    if let Some((_, r)) = &reference {
        let (w, h) = r.tree_size;
        meta = meta.with_dimensions(w.round().max(1.0) as u32, h.round().max(1.0) as u32);
        if let Some((_, s)) = &chosen {
            meta = meta.with_ssimulacra2(*s);
        }
    }
    if let Some(reason) = unverified {
        meta = meta.with_note(format!("structural cleanup only, not render-verified: {reason}"));
    }
    if choice.explicit() {
        meta = meta.with_note("Kept as SVG. Choose PNG or GIF to rasterize vector artwork.");
    }
    Ok(meta)
}

/// Picks the first candidate (they come smallest first) that is smaller than the input and
/// renders close enough to the original.
struct Verify<'a> {
    reference: Option<&'a Reference>,
    plan: &'a Plan,
    /// Size of the uncompressed input; candidates at least this large are pointless.
    limit: usize,
    sink: &'a dyn ProgressSink,
}

impl Verify<'_> {
    fn smallest_passing(
        &self,
        candidates: Vec<Candidate>,
        progress_from: usize,
        progress_to: usize,
    ) -> Result<Option<(String, f32)>, CodecError> {
        let total = candidates.len().max(1);
        for (i, c) in candidates.into_iter().enumerate() {
            check_cancel(self.sink)?;
            if c.text.len() >= self.limit {
                break;
            }
            let score = match self.reference {
                Some(r) => {
                    let exact = c.exact && self.plan.floor.is_none();
                    r.score(c.render_text.as_deref().unwrap_or(&c.text), exact, self.plan.floor.unwrap_or(100.0))
                }
                // Unverified output must at least be well-formed.
                None => dom::parse(&c.text).is_ok().then_some(100.0),
            };
            if let Some(score) = score {
                return Ok(Some((c.text, score)));
            }
            let done = progress_from + (progress_to - progress_from) * (i + 1) / total;
            self.sink.progress(u8::try_from(done).unwrap_or(90));
        }
        Ok(None)
    }
}

fn gzip_body(body: &[u8], intensity: Intensity) -> Result<Vec<u8>, CodecError> {
    const LARGE: usize = 2 * 1024 * 1024;
    if body.len() > ZOPFLI_MAX_INPUT {
        return gzip::compress_fast(body);
    }
    let iterations = match intensity {
        _ if body.len() > LARGE => 5,
        Intensity::Aggressive => 50,
        _ => 15,
    };
    gzip::compress(body, iterations)
}
