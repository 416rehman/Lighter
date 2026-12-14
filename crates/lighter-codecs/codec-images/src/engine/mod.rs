//! Compression pipelines (built with `engine-native`).
//!
//! Every job gathers candidates and returns the smallest: container-level rewrites and lossless
//! re-codes that keep pixels bit-exact, plus (when the intensity allows loss or `__quality` is
//! set) encodes whose quality is searched so SSIMULACRA2 stays at the intensity's target.

mod avif;
mod gif;
pub(crate) mod jpeg;
mod jxl;
mod png;
mod tiff;
mod webp;

use std::cell::{Cell, RefCell};

use image::RgbaImage;
use lighter_plugin_sdk::common::{Intensity, MetadataMode, OutputMode, SSIMULACRA2_FLOOR, SSIMULACRA2_PERCEPTUAL};
use lighter_plugin_sdk::{CodecError, InputSource, OutputMeta, ProgressSink, ResolvedConfig};

use crate::container;
use crate::decode::{self, DecodeOptions, SourceTraits};
use crate::limits;
use crate::meta::{Metadata, exif};
use crate::quality::{self, Probe, SearchPlan};
use crate::raster::Picture;
use crate::{FormatChoice, ImageFormat, preview, resize};

/// zlib stream of `data` with libdeflate at `level` (1-12).
pub(crate) fn zlib(data: &[u8], level: i32) -> Result<Vec<u8>, CodecError> {
    let lvl = libdeflater::CompressionLvl::new(level)
        .map_err(|_| CodecError::Other(format!("invalid deflate level {level}")))?;
    let mut c = libdeflater::Compressor::new(lvl);
    let mut out = decode::buffer::<u8>(c.zlib_compress_bound(data.len()))?;
    let n = c.zlib_compress(data, &mut out).map_err(|e| CodecError::Other(format!("deflate: {e}")))?;
    out.truncate(n);
    Ok(out)
}

/// Decodes an AVIF file on up to `threads` threads (scoring HEIC conversions).
pub(crate) fn decode_avif(data: &[u8], threads: usize) -> Result<Picture, CodecError> {
    avif::decode(data, threads)
}

/// Stack of the job's threads: decoders and encoders run there instead of on the caller's
/// thread, whose stack can be as small as 1 MiB (Windows main threads). Only reserved, not
/// committed, until used.
const JOB_STACK: usize = 16 << 20;

/// One finished output.
struct Candidate {
    data: Vec<u8>,
    format: ImageFormat,
    width: u32,
    height: u32,
    score: f32,
    /// Shown to the user only if this candidate wins.
    note: Option<String>,
}

#[derive(Default)]
struct Pool {
    best: Option<Candidate>,
}

impl Pool {
    fn offer(&mut self, c: Candidate) {
        if self.best.as_ref().is_none_or(|b| c.data.len() < b.data.len()) {
            self.best = Some(c);
        }
    }
}

/// Facts that decide whether a requested conversion can happen.
#[derive(Debug, Clone, Copy, Default)]
struct Facts {
    animated: bool,
    alpha: bool,
    cmyk: bool,
    /// A JPEG XL made by lossless JPEG recompression, which turns back into its JPEG exactly.
    jpeg_inside: bool,
    width: u32,
    height: u32,
}

impl Facts {
    fn of(pic: &Picture, traits: SourceTraits) -> Self {
        Self {
            animated: pic.is_animated(),
            alpha: pic.has_alpha(),
            cmyk: traits.cmyk,
            jpeg_inside: false,
            width: pic.width(),
            height: pic.height(),
        }
    }
}

struct Job<'a> {
    data: &'a [u8],
    source: ImageFormat,
    choice: FormatChoice,
    config: &'a ResolvedConfig,
    trimmed: Cell<bool>,
    duration_ms: Cell<Option<u64>>,
    intensity: Intensity,
    mode: MetadataMode,
    /// `__quality` (0-100) from the target-size solver.
    quality: Option<f32>,
    /// `__scale` (0-1) from the target-size solver.
    solver_scale: Option<f64>,
    /// `__max_width`/`__max_height` of an embedded request: the displayed (oriented) size must
    /// fit inside, aspect kept, never upscaled.
    max_dimensions: Option<(u32, u32)>,
    request: resize::Request,
    edit: Cell<Option<resize::Plan>>,
    /// `__keep_orientation`: keep the stored pixel order and the orientation tag rather than
    /// rotating the pixels upright (formats that store the tag: JPEG, PNG and WebP in EXIF, TIFF
    /// in its page).
    keep_orientation: bool,
    /// Scale that fits the source inside `max_dimensions`, once its size is known.
    fit: Cell<Option<f64>>,
    sink: &'a dyn ProgressSink,
    /// `__threads`: the CPU slots the scheduler granted this job.
    threads: usize,
    /// `__preview_px`: preview long edge, `None` when nobody shows previews.
    preview_edge: Option<u32>,
    notes: RefCell<Vec<String>>,
    progress: Cell<u8>,
    previewed: Cell<bool>,
    /// Display size of the source (after orientation).
    shown: Cell<Option<(u32, u32)>>,
}

impl Job<'_> {
    fn cancelled(&self) -> bool {
        self.sink.is_cancelled()
    }

    fn check(&self) -> Result<(), CodecError> {
        if self.cancelled() { Err(CodecError::Cancelled) } else { Ok(()) }
    }

    fn advance(&self, to: u8) {
        if to > self.progress.get() {
            self.progress.set(to.min(99));
            self.sink.progress(to.min(99));
        }
    }

    fn note(&self, text: impl Into<String>) {
        let text = text.into();
        let mut notes = self.notes.borrow_mut();
        if !notes.contains(&text) {
            notes.push(text);
        }
    }

    /// Emits the preview once; also records the display size unless the caller set it (the
    /// JPEG preview is a 1:8 thumbnail).
    fn preview(&self, img: &RgbaImage, orientation: u8) {
        if self.shown.get().is_none() {
            self.set_shown(img.width(), img.height(), orientation);
        }
        if !self.previewed.replace(true) {
            preview::emit(self.sink, img, orientation, self.preview_edge);
        }
    }

    fn set_shown(&self, width: u32, height: u32, orientation: u8) {
        let (w, h) = crate::orient::oriented_size(width, height, orientation);
        self.shown.set(Some((w, h)));
        let edit = self.request.plan((w, h));
        self.edit.set(edit);
        let size = edit.map_or((w, h), |plan| plan.size);
        self.fit.set(self.max_dimensions.and_then(|bound| fit_scale(size, bound)));
    }

    /// The resampling every pixel output gets: the solver's scale on top of the fit inside
    /// `max_dimensions`. Known once the source size is ([`Job::set_shown`]).
    fn scale(&self) -> Option<f64> {
        match (self.fit.get(), self.solver_scale) {
            (Some(fit), Some(solver)) => Some(fit * solver),
            (fit, solver) => fit.or(solver),
        }
    }

    fn resamples(&self) -> bool {
        self.edit.get().is_some() || self.scale().is_some()
    }

    /// Whether pixel outputs in `target` keep the stored pixel order and the orientation tag.
    fn keeps_orientation(&self, target: ImageFormat) -> bool {
        self.keep_orientation
            && matches!(target, ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP | ImageFormat::Tiff)
    }

    /// Loss is allowed (Balanced/Aggressive, or the solver asked for a quality).
    fn lossy(&self) -> bool {
        self.quality.is_some() || self.intensity != Intensity::Lossless
    }

    /// Same-format rewrites that keep the original pixels apply (no solver override, no resize).
    fn keeps_pixels(&self) -> bool {
        self.quality.is_none() && !self.resamples()
    }

    fn aggressive(&self) -> bool {
        self.intensity == Intensity::Aggressive
    }

    fn target_score(&self) -> (f32, f32) {
        if self.aggressive() { (70.0, SSIMULACRA2_FLOOR) } else { (SSIMULACRA2_PERCEPTUAL, SSIMULACRA2_PERCEPTUAL) }
    }

    fn converting(&self) -> bool {
        self.choice.explicit() && self.source.target(self.choice) != self.source
    }

    /// An explicit conversion must produce the requested format or explain why it can't.
    fn target(&self, f: &Facts) -> Result<ImageFormat, CodecError> {
        let wanted = self.source.target(self.choice);
        if !self.converting() {
            return Ok(wanted);
        }
        let reason = match wanted {
            ImageFormat::Jpeg if f.jpeg_inside && self.keeps_pixels() => None,
            ImageFormat::Jpeg | ImageFormat::Avif if f.animated => {
                Some(format!("{} output is still-image only. Choose WebP or PNG to keep the animation.", wanted.name()))
            }
            ImageFormat::Jpeg if f.alpha && self.config.output_mode() == OutputMode::Overwrite => {
                Some("JPEG replaces transparency with white. Choose Beside to keep the transparent original.".into())
            }
            ImageFormat::Jpeg | ImageFormat::Avif if self.intensity == Intensity::Lossless => Some(format!(
                "{} conversion requires Balanced or Aggressive intensity. Choose PNG for lossless output.",
                wanted.name()
            )),
            _ if f.cmyk => Some("CMYK images cannot be converted without colour management".to_owned()),
            ImageFormat::WebP if f.width > webp::MAX_SIDE || f.height > webp::MAX_SIDE => {
                Some(format!("WebP stores at most {} px per side", webp::MAX_SIDE))
            }
            _ => None,
        };
        match reason {
            Some(r) => Err(CodecError::Unsupported(r)),
            None => Ok(wanted),
        }
    }

    fn candidate(&self, data: Vec<u8>, format: ImageFormat, width: u32, height: u32, score: f32) -> Candidate {
        Candidate { data, format, width, height, score, note: None }
    }
}

/// Compresses one raster file of `format` within the job's thread budget: every engine that
/// parallelises (oxipng, libimagequant, rav1e via rayon; libjxl, rav1d and libwebp with their
/// own thread counts; the SSIMULACRA2 scorer) is held to `__threads` threads in total.
pub(crate) fn compress(
    format: ImageFormat,
    input: &InputSource,
    config: &ResolvedConfig,
    sink: &dyn ProgressSink,
) -> Result<OutputMeta, CodecError> {
    let threads = config.thread_budget().max(1);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .stack_size(JOB_STACK)
        .thread_name(|i| format!("lighter-image-{i}"))
        .build()
        .map_err(|e| CodecError::Other(format!("could not start the encoder threads: {e}")))?;
    pool.install(|| compress_job(format, input, config, sink, threads))
}

fn compress_job(
    format: ImageFormat,
    input: &InputSource,
    config: &ResolvedConfig,
    sink: &dyn ProgressSink,
    threads: usize,
) -> Result<OutputMeta, CodecError> {
    let bytes = input.read_all(limits::MAX_INPUT_BYTES).map_err(|e| match e.kind() {
        std::io::ErrorKind::OutOfMemory => {
            CodecError::LimitExceeded(format!("file is larger than {} MB", limits::MAX_INPUT_BYTES >> 20))
        }
        _ => CodecError::from(e),
    })?;
    let data: &[u8] = &bytes;
    if crate::sniff::confidence(format, data) == 0 {
        return Err(CodecError::Corrupt(format!("the file is not a valid {} image", format.name())));
    }
    let credentials = container::check_content_credentials(format, data, config.metadata())?;
    let job = Job {
        data,
        source: format,
        choice: FormatChoice::from_config(config),
        config,
        trimmed: Cell::new(false),
        duration_ms: Cell::new(None),
        intensity: config.intensity(),
        mode: config.metadata(),
        quality: config.quality_override().map(|q| q as f32),
        solver_scale: config.scale_override(),
        max_dimensions: config.max_dimensions(),
        request: resize::Request::read(config),
        edit: Cell::new(None),
        keep_orientation: config.preserve_orientation_tag(),
        fit: Cell::new(None),
        sink,
        threads,
        preview_edge: config.preview_long_edge(),
        notes: RefCell::new(Vec::new()),
        progress: Cell::new(0),
        previewed: Cell::new(false),
        shown: Cell::new(None),
    };
    job.advance(1);
    if job.choice == FormatChoice::Pdf {
        return pdf_export_source(format, &job, credentials);
    }
    let best = match format {
        ImageFormat::Png => png_source(&job),
        ImageFormat::Jpeg => jpeg_source(&job),
        ImageFormat::WebP => webp_source(&job),
        ImageFormat::Avif => avif_source(&job),
        ImageFormat::Jxl => jxl_source(&job),
        ImageFormat::Gif => gif_source(&job),
        ImageFormat::Tiff => tiff_source(&job),
        ImageFormat::Bmp => bmp_source(&job),
        ImageFormat::Heic => Err(CodecError::Unsupported("HEIC is handled by the FFmpeg pipeline".into())),
    }?;
    job.check()?;
    let best = match best {
        Some(mut c) if c.format == ImageFormat::Png && job.aggressive() => {
            job.advance(92);
            match png::finish(&c.data, job.lossy()) {
                Ok(Some(smaller)) => c.data = smaller,
                Ok(None) => {}
                Err(e) => sink.log(&format!("Final PNG pass skipped: {}", e.message())),
            }
            job.check()?;
            Some(c)
        }
        other => other,
    };
    let transformed = job.edit.get().is_some() || job.converting() || job.trimmed.get();
    let mut out = match best {
        Some(c) if transformed || c.data.len() < data.len() => {
            let ext = if c.format == format && !input.extension().is_empty() {
                input.extension()
            } else {
                c.format.extension().to_owned()
            };
            let mut out = OutputMeta::bytes(c.data, ext).with_ssimulacra2(c.score);
            out.transformed = transformed;
            out.duration_ms = job.duration_ms.get();
            // Zero when only the container was rewritten and the pixels were never decoded.
            if c.width > 0 && c.height > 0 {
                out = out.with_dimensions(c.width, c.height);
            }
            if let Some(n) = c.note {
                out = out.with_note(n);
            }
            if credentials {
                out = out.with_note(container::CREDENTIALS_REMOVED);
            }
            out
        }
        None if transformed => {
            let why = job.notes.borrow().join(" ");
            if job.converting() {
                let target = format.target(job.choice).name();
                return Err(CodecError::Unsupported(format!("Could not convert to {target}. {why}").trim_end().into()));
            }
            if job.trimmed.get() {
                return Err(CodecError::Unsupported(format!("Could not trim this GIF. {why}").trim_end().into()));
            }
            return Err(CodecError::Unsupported(if why.is_empty() {
                "This image cannot be resized in the selected format.".to_owned()
            } else {
                format!("Cannot resize this image. {why}")
            }));
        }
        // Nothing beat the input: the core reports it as optimal.
        _ => {
            let wanted = format.target(job.choice);
            if wanted != format && !job.notes.borrow().iter().any(|n| n.starts_with("Kept as")) {
                job.note(format!(
                    "Kept as {}: no {} version reached the quality target at a smaller size.",
                    format.name(),
                    wanted.name()
                ));
            }
            // The target-size solver reads an unchanged copy as its full-quality candidate and
            // goes on to lower qualities and scales; any other job just answers.
            let solving = job.quality.is_some()
                || job.solver_scale.is_some()
                || config.target_bytes().is_some()
                || config.max_size().is_some_and(|max| data.len() as u64 > max);
            if !solving {
                let why = job.notes.borrow().join(" ");
                let why = if why.is_empty() { format!("no smaller {} found", format.name()) } else { why };
                return Err(CodecError::AlreadyOptimal(why));
            }
            let out = OutputMeta::bytes(data.to_vec(), input.extension()).with_ssimulacra2(100.0);
            match job.shown.get() {
                Some((w, h)) => out.with_dimensions(w, h),
                None => out,
            }
        }
    };
    for n in job.notes.borrow().iter() {
        out = out.with_note(n.clone());
    }
    sink.progress(100);
    Ok(out)
}

/// Encoder-facing metadata for pixel outputs.
struct OutMeta {
    icc: Option<Vec<u8>>,
    exif: Option<Vec<u8>>,
    xmp: Option<Vec<u8>>,
    /// Extra JPEG segments carried in Keep mode (JPEG sources only).
    jpeg_keep: Vec<(u8, Vec<u8>)>,
    /// Chroma subsampling of a JPEG source.
    subsampling: Option<jpeg::Subsampling>,
}

impl OutMeta {
    /// Metadata for pixels in `meta.orientation`: upright (1) after baking, or as stored with
    /// the tag kept.
    fn new(meta: &Metadata, mode: MetadataMode) -> Self {
        Self {
            icc: meta.icc.clone(),
            exif: meta.exif_for_output(mode, meta.orientation == 1),
            xmp: meta.xmp_for_output(mode).map(<[u8]>::to_vec),
            jpeg_keep: meta.iptc_for_output(mode).map(|iptc| vec![(0xED, iptc.to_vec())]).unwrap_or_default(),
            subsampling: None,
        }
    }

    fn icc_for(&self, gray: bool) -> Option<&[u8]> {
        let icc = self.icc.as_deref()?;
        let space = crate::meta::icc::color_space(icc)?;
        let fits = if gray { space == *b"GRAY" || space == *b"RGB " } else { space == *b"RGB " };
        fits.then_some(icc)
    }

    fn jpeg_markers(&self, gray: bool) -> jpeg::Markers {
        let mut m: jpeg::Markers = Vec::new();
        if let Some(e) = &self.exif {
            m.push((0xE1, container::jpeg::exif_segment(e)));
        }
        if let Some(x) = self.xmp.as_deref().and_then(container::jpeg::xmp_segment) {
            m.push((0xE1, x));
        }
        // A gray JPEG takes only a gray profile.
        let icc = self.icc.as_deref().filter(|icc| {
            let space = crate::meta::icc::color_space(icc);
            if gray { space == Some(*b"GRAY") } else { space == Some(*b"RGB ") }
        });
        if let Some(icc) = icc {
            m.extend(container::jpeg::icc_segments(icc).into_iter().map(|s| (0xE2, s)));
        }
        m.extend(self.jpeg_keep.iter().cloned());
        m
    }
}

/// An encode plus, when cheaper than decoding the bytes, its decoded pixels for scoring.
struct Encoded {
    data: Vec<u8>,
    decoded: Option<Picture>,
}

/// The quality search for `target`. With `settle`, the best probe is used even when none reaches
/// the floor (see [`pixel_candidates`]).
fn plan_for(job: &Job<'_>, target: ImageFormat, settle: bool) -> SearchPlan {
    let (target_score, floor) = job.target_score();
    let floor = if settle { 0.0 } else { floor };
    let a = job.aggressive();
    let (min_q, max_q, start_q, max_encodes) = match target {
        ImageFormat::Jpeg => (30.0, 95.0, if a { 62.0 } else { 80.0 }, 5),
        ImageFormat::WebP => (30.0, 95.0, if a { 65.0 } else { 82.0 }, 5),
        ImageFormat::Avif => (30.0, 95.0, if a { 58.0 } else { 78.0 }, 3),
        ImageFormat::Jxl => (30.0, 98.0, if a { 70.0 } else { 86.0 }, 4),
        _ => (40.0, 100.0, if a { 65.0 } else { 85.0 }, 3),
    };
    SearchPlan { min_q, max_q, start_q, target: target_score, floor, max_encodes }
}

/// Approximate peak working memory per pixel of encoding and scoring `target`.
fn bytes_per_pixel(target: ImageFormat, lossy: bool) -> u64 {
    let encode = match target {
        ImageFormat::Png | ImageFormat::Gif => 16,
        ImageFormat::Jpeg => 12,
        ImageFormat::WebP => 24,
        ImageFormat::Avif => 48,
        ImageFormat::Jxl => 64,
        ImageFormat::Tiff | ImageFormat::Bmp | ImageFormat::Heic => 12,
    };
    // Source pixels, reference and decoded probe (RGBA8) plus the scorer's working rows.
    encode + if lossy { 16 } else { 4 }
}

/// Checks that encoding `pic` as `target` fits the memory budget. Besides the decoded frames
/// (4 bytes per pixel), animation encoders hold per-frame data: the GIF optimiser's frame
/// rectangles (plus the remapped frames when quantising), libjxl's frame queue, and the APNG
/// stream that oxipng then expands again; libwebp keeps only a few frames.
fn working_memory(pic: &Picture, target: ImageFormat, lossy: bool) -> Result<(), CodecError> {
    let (w, h) = (pic.width(), pic.height());
    limits::check_memory(w, h, bytes_per_pixel(target, lossy))?;
    if pic.is_animated() {
        let per_frame = match target {
            ImageFormat::Gif if lossy => 12,
            ImageFormat::Png => 12,
            ImageFormat::WebP => 5,
            _ => 8,
        };
        limits::check_frames_memory(w, h, pic.frames.len(), per_frame)?;
    }
    Ok(())
}

fn encode_at(
    job: &Job<'_>,
    pic: &Picture,
    target: ImageFormat,
    q: Option<f32>,
    om: &OutMeta,
) -> Result<Encoded, CodecError> {
    job.check()?;
    let cancel = || job.cancelled();
    let first = pic.first();
    let (w, h) = (pic.width(), pic.height());
    let gray = pic.is_gray();
    let data = match (target, q) {
        (ImageFormat::Png, None) => {
            let opts = png::options(job.lossy());
            let (icc, aux) = png::metadata_chunks(&pic.meta, job.mode, gray, pic.meta.orientation == 1);
            if pic.is_animated() {
                png::encode_animation(pic, icc.as_deref(), &aux, &opts)?
            } else {
                png::encode_rgba(first, pic.rgba16.as_deref(), icc.as_deref(), aux, &opts)?
            }
        }
        #[cfg(feature = "engine-gpl")]
        (ImageFormat::Png, Some(q)) => {
            let Some((palette, indices)) = png::quantize(first, q.round().clamp(0.0, 100.0) as u8, 1.0)? else {
                return Err(CodecError::Unsupported("palette quantisation cannot reach this quality".into()));
            };
            let decoded = Picture::still(png::expand_indexed(w, h, &palette, &indices), Metadata::new());
            let opts = png::options(true);
            let (icc, aux) = png::metadata_chunks(&pic.meta, job.mode, false, pic.meta.orientation == 1);
            let data = png::encode_indexed(w, h, &palette, indices, icc.as_deref(), aux, &opts)?;
            return Ok(Encoded { data, decoded: Some(decoded) });
        }
        (ImageFormat::Gif, None) => gif::encode_lossless(pic, &cancel)?,
        #[cfg(feature = "engine-gpl")]
        (ImageFormat::Gif, Some(q)) => {
            let Some((data, decoded)) = gif::encode_quantized(pic, q.round().clamp(0.0, 100.0) as u8, &cancel)? else {
                return Err(CodecError::Unsupported("palette quantisation cannot reach this quality".into()));
            };
            return Ok(Encoded { data, decoded: Some(decoded) });
        }
        (ImageFormat::Jpeg, Some(q)) => {
            let sub =
                om.subsampling.unwrap_or(if q >= 90.0 { jpeg::Subsampling::S444 } else { jpeg::Subsampling::S420 });
            jpeg::encode(first, q, gray, sub, &om.jpeg_markers(gray))?
        }
        (ImageFormat::WebP, q) => {
            let settings = webp::Settings {
                lossless: q.is_none(),
                quality: q.unwrap_or(100.0),
                level: if job.aggressive() && u64::from(w) * u64::from(h) <= 4_000_000 { 9 } else { 6 },
                method: if job.aggressive() { 6 } else { 5 },
                exact: q.is_none(),
                threads: job.threads,
            };
            let raw = if pic.is_animated() {
                webp::encode_animation(pic, &settings, job.aggressive(), &cancel)?
            } else {
                webp::encode_still(first, &settings, &cancel)?
            };
            container::riff::with_metadata(&raw, om.icc_for(false), om.exif.as_deref(), om.xmp.as_deref(), false)?
        }
        (ImageFormat::Avif, Some(q)) => {
            let s = avif::Settings { quality: q, speed: if job.aggressive() { 5 } else { 7 }, threads: job.threads };
            avif::encode(first, s, om.icc_for(false), om.exif.as_deref(), om.xmp.as_deref())?
        }
        (ImageFormat::Jxl, q) => {
            let s = jxl::Settings {
                quality: q,
                effort: if job.aggressive() { 8 } else { 7 },
                keep_invisible: q.is_none(),
                threads: job.threads,
            };
            let raw = jxl::encode(pic, om.icc_for(gray), s, &cancel)?;
            container::jxl::with_metadata(&raw, om.exif.as_deref(), om.xmp.as_deref())?
        }
        (ImageFormat::Tiff, None) => {
            tiff::encode_rgba(first, om.icc_for(false), pic.meta.orientation, if job.aggressive() { 12 } else { 9 })?
        }
        (ImageFormat::Bmp, None) => container::bmp::encode(first),
        (t, _) => return Err(CodecError::Unsupported(format!("{} cannot be produced this way", t.name()))),
    };
    Ok(Encoded { data, decoded: None })
}

/// Decodes an encoded candidate for scoring.
fn decode_output(target: ImageFormat, data: &[u8], animated: bool, threads: usize) -> Result<Picture, CodecError> {
    let opts = if animated { DecodeOptions::FULL } else { DecodeOptions::FIRST_FRAME };
    match target {
        ImageFormat::Avif => avif::decode(data, threads),
        ImageFormat::WebP if !animated => Ok(Picture::still(webp::decode_rgba(data)?, Metadata::new())),
        other => decode::decode(other, data, opts).map(|d| d.0),
    }
}

fn pdf_export_source(format: ImageFormat, job: &Job<'_>, credentials: bool) -> Result<OutputMeta, CodecError> {
    if format == ImageFormat::Heic {
        return Err(CodecError::Unsupported("HEIC is handled by the FFmpeg pipeline".into()));
    }
    let mut pic = match format {
        ImageFormat::Avif => avif::decode(job.data, job.threads)?,
        other => decode::decode(other, job.data, DecodeOptions::FIRST_FRAME)?.0,
    };
    job.advance(15);
    job.preview(pic.first(), pic.meta.orientation);
    prepare(job, &mut pic, ImageFormat::Png)?;
    job.check()?;
    job.advance(55);
    let (w, h) = pic.first().dimensions();
    let pdf = if job.lossy() && !pic.has_alpha() {
        let jpeg = jpeg::encode(pic.first(), 85.0, pic.is_gray(), jpeg::Subsampling::S420, &Vec::new())?;
        crate::pdf_export::encode_jpeg_bytes(&jpeg, w, h, pic.is_gray())
    } else {
        crate::pdf_export::encode_rgba(pic.first())?
    };
    job.advance(100);
    let mut out = OutputMeta::bytes(pdf, "pdf").with_dimensions(w, h);
    out.transformed = true;
    for note in job.notes.borrow().iter() {
        out = out.with_note(note.clone());
    }
    if credentials {
        out = out.with_note(container::CREDENTIALS_REMOVED);
    }
    Ok(out)
}

/// SSIMULACRA2 of `out` against `reference` on up to `threads` threads; the minimum over
/// sampled frames of animations.
fn score(reference: &Picture, out: &Picture, threads: usize) -> f32 {
    let n = reference.frames.len();
    if n <= 1 || out.frames.len() != n {
        return quality::ssimulacra2_threads(reference.first(), out.first(), threads);
    }
    let mut picks = vec![0, n / 2, n - 1];
    picks.dedup();
    picks
        .iter()
        .map(|&i| quality::ssimulacra2_threads(&reference.frames[i].rgba, &out.frames[i].rgba, threads))
        .fold(100.0, f32::min)
}

/// Encodes `pic` as `target`: losslessly when wanted, and lossily (searched or at the solver's
/// quality) when allowed.
fn pixel_candidates(
    job: &Job<'_>,
    pic: &Picture,
    target: ImageFormat,
    src: SourceTraits,
    om: &OutMeta,
    pool: &mut Pool,
    skip_lossless: bool,
) -> Result<(), CodecError> {
    // Reported as displayed: the pixels are upright unless the orientation tag was kept.
    let (w, h) = crate::orient::oriented_size(pic.width(), pic.height(), pic.meta.orientation);
    if target == ImageFormat::Gif && job.converting() {
        let exported = crate::gif_export::encode(pic, job.config, |i| {
            job.check()?;
            job.advance(40 + (i * 50 / pic.frames.len()) as u8);
            Ok(())
        })?;
        for note in exported.notes {
            job.note(note);
        }
        job.duration_ms.set(exported.duration_ms);
        pool.offer(job.candidate(exported.data, target, w, h, exported.score));
        job.advance(90);
        return Ok(());
    }
    let lossless_target = matches!(
        target,
        ImageFormat::Png
            | ImageFormat::WebP
            | ImageFormat::Jxl
            | ImageFormat::Gif
            | ImageFormat::Tiff
            | ImageFormat::Bmp
    );
    let lossy_target = matches!(target, ImageFormat::Jpeg | ImageFormat::WebP | ImageFormat::Avif | ImageFormat::Jxl)
        || (matches!(target, ImageFormat::Png | ImageFormat::Gif) && cfg!(feature = "engine-gpl"));
    let graphic = src.lossless && crate::raster::count_colors(pic.first(), 4096).is_some();
    // `lossy_candidate` stores a PNG that fits a palette (or is animated) exactly instead.
    let lossy_applies = lossy_target
        && !(target == ImageFormat::Png
            && (pic.is_animated() || crate::raster::count_colors(pic.first(), 256).is_some()));
    // The solver's quality steers lossy encodes only. Where none applies (a TIFF, a palette PNG),
    // the lossless encode is the solver's candidate, so its downscale pass still gets an output.
    let want_lossless = lossless_target
        && !skip_lossless
        && match job.quality {
            Some(_) => !lossy_applies,
            None => !job.lossy() || graphic || !lossy_target || (job.converting() && target == ImageFormat::Png),
        };
    // Resampled pixels are no longer the source's: a format without a lossless mode encodes them
    // at the perceptual target even under Lossless intensity.
    let want_lossy = lossy_target
        && (job.lossy() || (!lossless_target && job.resamples()))
        && !(job.converting() && target == ImageFormat::Png && job.quality.is_none());
    // A picture that must fit a bound (embedded media) has to come back fitted. From exact
    // pixels, the lossless encode stands in when no quality reaches the target; with no lossless
    // form to fall back on (a JPEG, a lossy WebP), the closest quality is used instead of none.
    let fitted = (job.fit.get().is_some() || job.edit.get().is_some() || job.converting() || job.trimmed.get())
        && job.quality.is_none();
    let lossless_fallback = fitted && lossless_target && !skip_lossless && (src.lossless || job.converting());
    let lossless = |pool: &mut Pool| -> Result<(), CodecError> {
        if let Err(e) = working_memory(pic, target, false) {
            job.note(e.message().to_owned());
            return Ok(());
        }
        match encode_at(job, pic, target, None, om) {
            Ok(e) => pool.offer(job.candidate(e.data, target, w, h, 100.0)),
            Err(CodecError::Unsupported(m)) => job.note(m),
            Err(e) => return Err(e),
        }
        Ok(())
    };
    if want_lossless {
        lossless(pool)?;
        job.advance(if want_lossy { 45 } else { 90 });
    }
    if want_lossy {
        lossy_candidate(job, pic, target, om, pool, fitted && !lossless_fallback)?;
    }
    if lossless_fallback && !want_lossless && pool.best.is_none() {
        lossless(pool)?;
    }
    job.advance(90);
    Ok(())
}

/// The searched (or solver-set) lossy encode of `pic` as `target`, offered to `pool` when a
/// probe is acceptable. With `settle`, the best probe is acceptable whatever its score.
fn lossy_candidate(
    job: &Job<'_>,
    pic: &Picture,
    target: ImageFormat,
    om: &OutMeta,
    pool: &mut Pool,
    settle: bool,
) -> Result<(), CodecError> {
    let (w, h) = crate::orient::oriented_size(pic.width(), pic.height(), pic.meta.orientation);
    if let Err(e) = working_memory(pic, target, true) {
        job.note(e.message().to_owned());
        return Ok(());
    }
    if target == ImageFormat::Png && crate::raster::count_colors(pic.first(), 256).is_some() && !pic.is_animated() {
        // Already fits a palette: the lossless path stores it exactly.
        return Ok(());
    }
    if pic.is_animated() && target == ImageFormat::Png {
        return Ok(());
    }
    let plan = plan_for(job, target, settle);
    let mut probe = |q: f32| -> Result<Probe, CodecError> {
        let e = encode_at(job, pic, target, Some(q), om)?;
        let decoded = match e.decoded {
            Some(d) => d,
            None => decode_output(target, &e.data, pic.is_animated(), job.threads)?,
        };
        job.check()?;
        Ok(Probe { quality: q, score: score(pic, &decoded, job.threads), data: e.data })
    };
    let start = job.progress.get().max(40);
    let found = match job.quality {
        Some(solver_q) => {
            let q = plan.min_q + (plan.max_q - plan.min_q) * solver_q / 100.0;
            Some(probe(q)?)
        }
        None => quality::search(&plan, &mut probe, |i| {
            job.advance(start + ((90 - start) as usize * (i + 1) / plan.max_encodes) as u8);
            job.check()
        })?,
    };
    if let Some(p) = found {
        job.sink.log(&format!(
            "{} at quality {:.0}: SSIMULACRA2 {:.1}, {} bytes",
            target.name(),
            p.quality,
            p.score,
            p.data.len()
        ));
        pool.offer(job.candidate(p.data, target, w, h, p.score));
    }
    Ok(())
}

/// Turns the pixels upright (unless `target` keeps the orientation tag) and applies the job's
/// scale before pixel encodes.
fn prepare(job: &Job<'_>, pic: &mut Picture, target: ImageFormat) -> Result<(), CodecError> {
    if !job.keeps_orientation(target) {
        pic.bake_orientation();
    }
    if let Some(plan) = job.edit.get() {
        // Apply the user edit and any solver/embedded bounds in one resampling
        // pass. An orientation tag retained by the caller swaps the axes back.
        let (w, h) = plan.size;
        let (w, h) = job.scale().map_or((w, h), |s| resize::scaled_size(w, h, s));
        let stored = crate::orient::oriented_size(w, h, pic.meta.orientation);
        resize::resize_picture(pic, stored, plan.crop)?;
    } else if let Some(s) = job.scale() {
        resize::scale_picture(pic, s)?;
    }
    if target == ImageFormat::Jpeg && job.converting() && pic.has_alpha() {
        // Flatten once, after resize, so all quality probes use the same white background.
        for px in pic.frames[0].rgba.pixels_mut() {
            let alpha = u32::from(px.0[3]);
            for c in &mut px.0[..3] {
                *c = ((u32::from(*c) * alpha + 255 * (255 - alpha) + 127) / 255) as u8;
            }
            px.0[3] = 255;
        }
        pic.rgba16 = None;
        job.note("JPEG replaced transparency with white.");
    }
    Ok(())
}

/// The scale that fits `shown` inside `bound` (aspect kept), or `None` when it already fits.
/// Rounding the scaled sides never leaves the bound: each scaled side is at most its bound,
/// which is a whole number.
fn fit_scale((w, h): (u32, u32), (max_w, max_h): (u32, u32)) -> Option<f64> {
    let scale = (f64::from(max_w.max(1)) / f64::from(w.max(1))).min(f64::from(max_h.max(1)) / f64::from(h.max(1)));
    (scale < 1.0).then_some(scale)
}

fn png_source(job: &Job<'_>) -> Result<Option<Candidate>, CodecError> {
    let mut dec = decode::decode_png(job.data, DecodeOptions::FULL)?;
    job.advance(10);
    job.preview(dec.picture.first(), dec.picture.meta.orientation);
    let facts = Facts::of(&dec.picture, SourceTraits { lossless: true, ..SourceTraits::default() });
    let target = job.target(&facts)?;
    let mut pool = Pool::default();
    let (w, h) = (dec.picture.width(), dec.picture.height());
    if target == ImageFormat::Png && job.keeps_pixels() {
        limits::check_memory(w, h, bytes_per_pixel(ImageFormat::Png, false))?;
        let aux = png::carried_chunks(job.data, job.mode, &dec.picture.meta)?;
        let opts = png::options(job.lossy());
        let out = if dec.animated {
            png::optimize_stream(&png::with_chunks(job.data, &aux)?, &opts)?
        } else {
            png::optimize_decoded(&mut dec, aux, &opts)?
        };
        let (dw, dh) = crate::orient::oriented_size(w, h, dec.picture.meta.orientation);
        pool.offer(job.candidate(out, ImageFormat::Png, dw, dh, 100.0));
        job.advance(40);
    }
    let mut pic = dec.picture;
    prepare(job, &mut pic, target)?;
    let om = OutMeta::new(&pic.meta, job.mode);
    let skip = target == ImageFormat::Png && job.keeps_pixels();
    pixel_candidates(
        job,
        &pic,
        target,
        SourceTraits { lossless: true, ..SourceTraits::default() },
        &om,
        &mut pool,
        skip,
    )?;
    Ok(pool.best)
}

/// Marker segments for a JPEG re-coded without rotating its pixels. With `mpf`, the index of
/// the secondary images is written too (see [`container::jpeg::Mpf::attach`]).
fn transcode_markers(
    info: &container::jpeg::JpegInfo<'_>,
    meta: &Metadata,
    mode: MetadataMode,
    mpf: Option<&container::jpeg::Mpf<'_>>,
) -> jpeg::Markers {
    let mut m: jpeg::Markers = Vec::new();
    match mode {
        MetadataMode::Keep => {
            m.extend(container::jpeg::keep_segments(info).map(|s| (s.marker, s.data.to_vec())));
        }
        MetadataMode::Strip => {
            if meta.orientation != 1 {
                m.push((0xE1, container::jpeg::exif_segment(&exif::minimal(meta.orientation))));
            }
            m.extend(container::jpeg::gain_map_segments(info).map(|s| (s.marker, s.data.to_vec())));
        }
    }
    if let Some(icc) = &meta.icc {
        m.extend(container::jpeg::icc_segments(icc).into_iter().map(|s| (0xE2, s)));
    }
    if let Some(mpf) = mpf {
        m.push((0xE2, mpf.segment.to_vec()));
    }
    m
}

/// Peak memory per pixel of decoding a JPEG for re-encoding: the decoder's planes, the RGBA
/// result and its oriented copy.
const JPEG_DECODE_BYTES_PER_PIXEL: u64 = 12;

/// Peak memory per pixel of holding a JPEG's DCT coefficients (16 bits per sample, up to four
/// full-resolution components) plus the re-coded output.
const JPEG_COEFFICIENT_BYTES_PER_PIXEL: u64 = 6;

const SECONDARY_DROPPED: &str = "Secondary images (such as an HDR gain map or depth map) were removed.";

fn jpeg_source(job: &Job<'_>) -> Result<Option<Candidate>, CodecError> {
    let info = container::jpeg::parse(job.data)?;
    limits::check_dimensions(info.width, info.height)?;
    let meta = info.metadata();
    let facts = Facts { cmyk: info.is_cmyk(), width: info.width, height: info.height, ..Facts::default() };
    let target = job.target(&facts)?;
    let (dw, dh) = crate::orient::oriented_size(info.width, info.height, meta.orientation);
    job.set_shown(info.width, info.height, meta.orientation);
    let mut pool = Pool::default();
    let mpf = container::jpeg::Mpf::find(job.data, &info).unwrap_or_else(|e| {
        job.note(format!("{SECONDARY_DROPPED} ({})", e.message()));
        None
    });
    let attach = |primary: Vec<u8>| match &mpf {
        Some(m) => m.attach(primary),
        None => Ok(primary),
    };
    let markers = transcode_markers(&info, &meta, job.mode, mpf.as_ref());
    let pixels_needed = !(target == ImageFormat::Jpeg || target == ImageFormat::Jxl) || job.lossy() || job.resamples();
    let decode_fits = limits::check_memory(info.width, info.height, JPEG_DECODE_BYTES_PER_PIXEL);
    let decodes = pixels_needed && !info.is_cmyk() && decode_fits.is_ok();
    // Without a full decode, the preview is rendered from the DCT coefficients.
    let coefficient_preview = job.preview_edge.filter(|_| !decodes);
    let transcodes = target == ImageFormat::Jpeg && job.keeps_pixels();
    if let Some(edge) = coefficient_preview.filter(|_| !transcodes) {
        match limits::check_memory(info.width, info.height, JPEG_COEFFICIENT_BYTES_PER_PIXEL)
            .and_then(|()| jpeg::preview(job.data, edge))
        {
            Ok(p) => job.preview(&p, meta.orientation),
            Err(e) => job.sink.log(&format!("No preview: {}", e.message())),
        }
    }
    if transcodes {
        limits::check_memory(info.width, info.height, JPEG_COEFFICIENT_BYTES_PER_PIXEL)?;
        let opts = jpeg::TranscodeOptions {
            baseline: job.data.len() < 32 << 10,
            preview: coefficient_preview,
            adobe: info.adobe_transform.is_some(),
        };
        let t = jpeg::transcode(job.data, &markers, opts)?;
        job.advance(30);
        if let Some(p) = &t.preview {
            job.preview(p, meta.orientation);
        }
        pool.offer(job.candidate(attach(t.progressive)?, ImageFormat::Jpeg, dw, dh, 100.0));
        if let Some(b) = t.baseline {
            pool.offer(job.candidate(attach(b)?, ImageFormat::Jpeg, dw, dh, 100.0));
        }
    }
    if target == ImageFormat::Jxl && job.keeps_pixels() {
        // The reconstruction data keeps whatever follows the primary image, so secondary
        // images survive the round trip.
        let source = match job.mode {
            MetadataMode::Keep => job.data.to_vec(),
            MetadataMode::Strip => attach(container::jpeg::with_segments(job.data, &markers)?)?,
        };
        let effort = if job.aggressive() { 9 } else { 7 };
        match jxl::recompress_jpeg(&source, effort, job.threads, &|| job.cancelled()) {
            Ok(out) => pool.offer(job.candidate(out, ImageFormat::Jxl, dw, dh, 100.0)),
            Err(CodecError::Unsupported(m)) => job.note(m),
            Err(e) => return Err(e),
        }
        job.advance(30);
    }
    if !pixels_needed {
        return Ok(pool.best);
    }
    if info.is_cmyk() {
        if job.lossy() {
            job.note("CMYK JPEGs are optimised losslessly only.");
        }
        return Ok(pool.best);
    }
    if let Err(e) = decode_fits {
        job.note(e.message().to_owned());
        return Ok(pool.best);
    }
    job.check()?;
    let rgba = decode::decode_jpeg_pixels(job.data, info.width, info.height)?;
    job.advance(40);
    job.preview(&rgba, meta.orientation);
    let source_orientation = meta.orientation;
    let mut pic = Picture::still(rgba, meta);
    prepare(job, &mut pic, target)?;
    let mut om = OutMeta::new(&pic.meta, job.mode);
    // A gain map still fits a re-encoded primary of the same geometry, not a rotated or scaled one.
    let keep_secondary = target == ImageFormat::Jpeg && pic.meta.orientation == source_orientation && !job.resamples();
    if target == ImageFormat::Jpeg {
        om.subsampling = Some(jpeg::Subsampling::from_factors(info.chroma_subsampling()));
        if job.mode == MetadataMode::Keep {
            // Carry other APPn/COM segments; EXIF, XMP and ICC come from `om` (its orientation
            // matches the pixels).
            om.jpeg_keep = container::jpeg::keep_segments(&info)
                .filter(|s| {
                    !(s.marker == 0xE1
                        && (s.data.starts_with(b"Exif\0") || s.data.starts_with(crate::meta::XMP_JPEG_SIGNATURE)))
                })
                .map(|s| (s.marker, s.data.to_vec()))
                .collect();
        }
        if let Some(m) = mpf.as_ref().filter(|_| keep_secondary) {
            if job.mode == MetadataMode::Strip {
                om.jpeg_keep.extend(container::jpeg::gain_map_segments(&info).map(|s| (s.marker, s.data.to_vec())));
            }
            om.jpeg_keep.push((0xE2, m.segment.to_vec()));
        }
    }
    let skip = matches!(target, ImageFormat::Jpeg | ImageFormat::Jxl) && !job.resamples();
    let mut encoded = Pool::default();
    pixel_candidates(job, &pic, target, SourceTraits::default(), &om, &mut encoded, skip)?;
    if let Some(mut c) = encoded.best {
        if mpf.is_some() {
            if keep_secondary {
                c.data = attach(c.data)?;
            } else {
                c.note = Some(SECONDARY_DROPPED.to_owned());
            }
        }
        pool.offer(c);
    }
    Ok(pool.best)
}

fn webp_source(job: &Job<'_>) -> Result<Option<Candidate>, CodecError> {
    let (mut pic, traits) = decode::decode(ImageFormat::WebP, job.data, DecodeOptions::FULL)?;
    job.advance(10);
    job.preview(pic.first(), pic.meta.orientation);
    let target = job.target(&Facts::of(&pic, traits))?;
    let mut pool = Pool::default();
    if target == ImageFormat::WebP && job.keeps_pixels() {
        let exif = pic.meta.exif_for_output(job.mode, false);
        let out = container::riff::with_metadata(
            job.data,
            pic.meta.icc.as_deref(),
            exif.as_deref(),
            pic.meta.xmp_for_output(job.mode),
            job.mode == MetadataMode::Keep,
        )?;
        let (dw, dh) = crate::orient::oriented_size(pic.width(), pic.height(), pic.meta.orientation);
        pool.offer(job.candidate(out, ImageFormat::WebP, dw, dh, 100.0));
    }
    prepare(job, &mut pic, target)?;
    let om = OutMeta::new(&pic.meta, job.mode);
    let skip = target == ImageFormat::WebP && !traits.lossless;
    pixel_candidates(job, &pic, target, traits, &om, &mut pool, skip)?;
    Ok(pool.best)
}

fn avif_source(job: &Job<'_>) -> Result<Option<Candidate>, CodecError> {
    let mut pic = avif::decode(job.data, job.threads)?;
    job.advance(15);
    job.preview(pic.first(), pic.meta.orientation);
    let traits = SourceTraits::default();
    let target = job.target(&Facts::of(&pic, traits))?;
    let mut pool = Pool::default();
    if target == ImageFormat::Avif && job.keeps_pixels() {
        let mut heif = container::heif::Heif::parse(job.data)?;
        if job.mode == MetadataMode::Strip {
            heif.strip_metadata();
        }
        let (dw, dh) = crate::orient::oriented_size(pic.width(), pic.height(), pic.meta.orientation);
        pool.offer(job.candidate(heif.write(), ImageFormat::Avif, dw, dh, 100.0));
    }
    prepare(job, &mut pic, target)?;
    let om = OutMeta::new(&pic.meta, job.mode);
    pixel_candidates(job, &pic, target, traits, &om, &mut pool, target == ImageFormat::Avif)?;
    Ok(pool.best)
}

fn jxl_source(job: &Job<'_>) -> Result<Option<Candidate>, CodecError> {
    let (mut pic, traits) = decode::decode(ImageFormat::Jxl, job.data, DecodeOptions::FULL)?;
    job.advance(15);
    job.preview(pic.first(), pic.meta.orientation);
    let facts = Facts { jpeg_inside: container::jxl::has_jpeg_reconstruction(job.data), ..Facts::of(&pic, traits) };
    let target = job.target(&facts)?;
    let mut pool = Pool::default();
    if target == ImageFormat::Jxl && job.keeps_pixels() && job.mode == MetadataMode::Strip {
        let s = container::jxl::strip_metadata(job.data)?;
        if s.dropped_jpeg_reconstruction {
            job.note("The data for restoring the original JPEG was removed along with its metadata.");
        }
        let (dw, dh) = crate::orient::oriented_size(pic.width(), pic.height(), pic.meta.orientation);
        pool.offer(job.candidate(s.data, ImageFormat::Jxl, dw, dh, 100.0));
    }
    if target == ImageFormat::Jpeg && job.keeps_pixels() {
        // A recompressed JPEG comes back bit-exact, then gets the usual lossless JPEG pass.
        if let Some(original) = jxl::reconstruct_jpeg(job.data, &|| job.cancelled())?
            && let Ok(info) = container::jpeg::parse(&original)
        {
            let meta = info.metadata();
            let mpf = container::jpeg::Mpf::find(&original, &info).ok().flatten();
            let markers = transcode_markers(&info, &meta, job.mode, mpf.as_ref());
            let opts = jpeg::TranscodeOptions {
                baseline: original.len() < 32 << 10,
                preview: None,
                adobe: info.adobe_transform.is_some(),
            };
            if let Ok(t) = jpeg::transcode(&original, &markers, opts) {
                let data = match &mpf {
                    Some(m) => m.attach(t.progressive)?,
                    None => t.progressive,
                };
                let (dw, dh) = crate::orient::oriented_size(info.width, info.height, meta.orientation);
                pool.offer(job.candidate(data, ImageFormat::Jpeg, dw, dh, 100.0));
            }
        }
    }
    prepare(job, &mut pic, target)?;
    let om = OutMeta::new(&pic.meta, job.mode);
    let skip = target == ImageFormat::Jxl && !traits.lossless;
    pixel_candidates(job, &pic, target, traits, &om, &mut pool, skip)?;
    Ok(pool.best)
}

fn gif_source(job: &Job<'_>) -> Result<Option<Candidate>, CodecError> {
    let (mut pic, traits) = decode::decode(ImageFormat::Gif, job.data, DecodeOptions::FULL)?;
    job.advance(15);
    job.trimmed.set(gif::trim(&mut pic, job.config)?);
    let duration = pic.frames.iter().map(|frame| u64::from(frame.delay_ms)).sum();
    job.duration_ms.set((duration > 0).then_some(duration));
    job.preview(pic.first(), 1);
    let target = job.target(&Facts::of(&pic, traits))?;
    if job.mode == MetadataMode::Keep
        && target == ImageFormat::Gif
        && (pic.meta.xmp.is_some() || pic.meta.icc.is_some())
    {
        job.note("GIF application metadata (XMP/ICC) is not carried into the re-encoded GIF.");
    }
    let mut pool = Pool::default();
    prepare(job, &mut pic, target)?;
    let om = OutMeta::new(&pic.meta, job.mode);
    if target == ImageFormat::Gif && job.resamples() && cfg!(feature = "engine-gpl") && job.quality.is_none() {
        // Scaled frames gain colours; a full-quality shared palette stands in for lossless.
        working_memory(&pic, ImageFormat::Gif, true)?;
        let e = encode_at(job, &pic, ImageFormat::Gif, Some(100.0), &om)?;
        let decoded =
            e.decoded.map_or_else(|| decode_output(ImageFormat::Gif, &e.data, pic.is_animated(), job.threads), Ok)?;
        let s = score(&pic, &decoded, job.threads);
        pool.offer(job.candidate(e.data, ImageFormat::Gif, pic.width(), pic.height(), s));
    }
    pixel_candidates(job, &pic, target, traits, &om, &mut pool, false)?;
    Ok(pool.best)
}

fn tiff_source(job: &Job<'_>) -> Result<Option<Candidate>, CodecError> {
    let structure = container::tiff::Tiff::parse(job.data)?;
    let pages = structure.pages.len();
    // The size is known before decoding, so a bound to fit is too, also for pages the pixel
    // decoder cannot show (which then cannot be fitted).
    if let Some(page) = structure.pages.first() {
        let big = structure.big_endian;
        let side = |tag| page.ifd.uint(tag, big).and_then(|v| u32::try_from(v).ok());
        if let (Some(w), Some(h)) = (side(container::tiff::TAG_WIDTH), side(container::tiff::TAG_HEIGHT)) {
            let o = page.ifd.uint(container::tiff::TAG_ORIENTATION, big).filter(|o| (1..=8).contains(o)).unwrap_or(1);
            job.set_shown(w, h, o as u8);
        }
    }
    let recode = |pool: &mut Pool, size: Option<(u32, u32)>| -> Result<(), CodecError> {
        let level = if job.aggressive() { 12 } else { 9 };
        let mut on_page = |i: usize, n: usize| {
            job.advance(10 + (80 * i / n.max(1)) as u8);
            job.check()
        };
        let r = tiff::recompress(job.data, job.mode, level, &mut on_page)?;
        if r.recoded_pages < r.pages {
            job.note(format!("{} of {} pages use compression that is kept as is.", r.pages - r.recoded_pages, r.pages));
        }
        let (w, h) = size.unwrap_or_default();
        pool.offer(job.candidate(r.data, ImageFormat::Tiff, w, h, 100.0));
        Ok(())
    };
    let mut pool = Pool::default();
    let in_place = ImageFormat::Tiff.target(job.choice) == ImageFormat::Tiff && !job.resamples();
    let (mut pic, traits) = match decode::decode(ImageFormat::Tiff, job.data, DecodeOptions::STILL) {
        Ok(d) => d,
        // Pages the pixel decoder cannot show can still be re-coded as stored.
        Err(CodecError::Unsupported(_)) if in_place => {
            recode(&mut pool, None)?;
            return Ok(pool.best);
        }
        Err(e) => return Err(e),
    };
    job.advance(10);
    job.preview(pic.first(), pic.meta.orientation);
    let target = job.target(&Facts::of(&pic, traits))?;
    let shown = crate::orient::oriented_size(pic.width(), pic.height(), pic.meta.orientation);
    if target == ImageFormat::Tiff && !job.resamples() {
        recode(&mut pool, Some(shown))?;
        return Ok(pool.best);
    }
    if pages > 1 && (job.edit.get().is_some() || job.converting()) {
        return Err(CodecError::Unsupported("Resizing or converting a multi-page TIFF would discard pages.".into()));
    }
    if pages > 1 {
        job.note(format!("Only the first of {pages} pages is kept."));
    }
    prepare(job, &mut pic, target)?;
    let om = OutMeta::new(&pic.meta, job.mode);
    pixel_candidates(job, &pic, target, traits, &om, &mut pool, false)?;
    Ok(pool.best)
}

fn bmp_source(job: &Job<'_>) -> Result<Option<Candidate>, CodecError> {
    let (mut pic, traits) = decode::decode(ImageFormat::Bmp, job.data, DecodeOptions::FIRST_FRAME)?;
    job.advance(10);
    job.preview(pic.first(), 1);
    let target = job.target(&Facts::of(&pic, traits))?;
    let mut pool = Pool::default();
    prepare(job, &mut pic, target)?;
    let om = OutMeta::new(&pic.meta, job.mode);
    pixel_candidates(job, &pic, target, traits, &om, &mut pool, false)?;
    Ok(pool.best)
}

#[cfg(test)]
mod tests;
