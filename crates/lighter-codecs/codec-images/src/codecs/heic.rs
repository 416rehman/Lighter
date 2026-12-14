//! HEIC/HEIF: the bundled FFmpeg decodes the HEVC tiles, this module assembles the picture
//! (grid, alpha, clean aperture, rotation, colour profile) and hands it to the target format's
//! encoder through the host as a PNG. Keeping HEIC can strip metadata without decoding
//! the picture. Explicit format conversions still need a decoder, even in lossless mode.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use image::RgbaImage;
use lighter_plugin_sdk::common::{Intensity, MetadataMode, OutputMode};
use lighter_plugin_sdk::host::{self, EmbeddedRequest, ToolInvocation};
use lighter_plugin_sdk::{CodecError, InputSource, OutputMeta, ParamValue, Preview, ProgressSink, ResolvedConfig};

use crate::container::{
    self,
    heif::{Grid, Heif, Item},
};
use crate::decode;
#[cfg(any(not(feature = "compact"), feature = "engine-native"))]
use crate::decode::DecodeOptions;
use crate::meta::{Metadata, icc};
use crate::raster::Picture;
use crate::{FORMAT, FormatChoice, ImageFormat, limits, preview};

/// Peak memory FFmpeg may use for one decode.
const FFMPEG_MEMORY: u64 = 2 << 30;

pub(crate) fn compress(
    input: &InputSource,
    config: &ResolvedConfig,
    sink: &dyn ProgressSink,
) -> Result<OutputMeta, CodecError> {
    let bytes = input.read_all(limits::MAX_INPUT_BYTES).map_err(|e| match e.kind() {
        std::io::ErrorKind::OutOfMemory => {
            CodecError::LimitExceeded(format!("file is larger than {} MB", limits::MAX_INPUT_BYTES >> 20))
        }
        _ => CodecError::from(e),
    })?;
    let data: &[u8] = &bytes;
    let heif = Heif::parse(data)?;
    let credentials = container::check_content_credentials(ImageFormat::Heic, data, config.metadata())?;
    sink.progress(2);
    let choice = FormatChoice::from_config(config);
    let target = ImageFormat::Heic.target(choice);
    let request = crate::resize::Request::read(config);
    let transform = shown_size(&heif).and_then(|size| request.plan(size)).is_some();
    let lossless = config.intensity() == Intensity::Lossless && config.quality_override().is_none();
    let mut notes = Vec::new();
    if target != ImageFormat::Heic {
        if choice.explicit()
            && config.intensity() == Intensity::Lossless
            && matches!(target, ImageFormat::Avif | ImageFormat::Jpeg)
        {
            return Err(CodecError::Unsupported(format!(
                "{} conversion requires Balanced or Aggressive intensity. Choose PNG for lossless output.",
                target.name()
            )));
        }
        if !transform && lossless && matches!(target, ImageFormat::Avif | ImageFormat::Jpeg) {
            notes.push(format!(
                "Kept as HEIC: {} cannot hold the image losslessly, which the Lossless intensity requires.",
                target.name()
            ));
        } else {
            match convert(&heif, data, config, target, sink) {
                Ok(Some(out)) if credentials => return Ok(out.with_note(container::CREDENTIALS_REMOVED)),
                Ok(Some(out)) => return Ok(out),
                Ok(None) if choice.explicit() => {
                    return Err(CodecError::Unsupported(format!("Could not convert HEIC to {}.", target.name())));
                }
                Ok(None) => {}
                Err(e) if choice.explicit() => return Err(e),
                Err(CodecError::Cancelled) => return Err(CodecError::Cancelled),
                Err(e @ (CodecError::EngineUnavailable(_) | CodecError::Tool(_) | CodecError::Unsupported(_))) => {
                    notes.push(format!("Kept as HEIC: {}", e.message()));
                }
                Err(e) => return Err(e),
            }
        }
    }
    if transform {
        return Err(CodecError::Unsupported(if target == ImageFormat::Heic {
            "Resizing HEIC needs an output format such as PNG or AVIF. Change Format from Keep.".into()
        } else {
            format!("Could not resize this HEIC. {}", notes.join(" "))
        }));
    }
    let mut rewritten = heif;
    if config.metadata() == MetadataMode::Strip {
        rewritten.strip_metadata();
    }
    let written = rewritten.write();
    if credentials && written.len() < data.len() {
        notes.push(container::CREDENTIALS_REMOVED.to_owned());
    }
    let mut out = OutputMeta::bytes(written, input.extension()).with_ssimulacra2(100.0);
    if let Some((w, h)) = shown_size(&rewritten) {
        out = out.with_dimensions(w, h);
    }
    for n in notes {
        out = out.with_note(n);
    }
    sink.progress(100);
    Ok(out)
}

/// Size of the primary image as displayed: its coded size, cropped by `clap`, turned by `irot`.
fn shown_size(heif: &Heif) -> Option<(u32, u32)> {
    let (w, h) = heif.ispe(heif.primary)?;
    let (crop, orientation) = heif.transforms(heif.primary, w, h).ok()?;
    let (w, h) = crop.map_or((w, h), |[_, _, cw, ch]| (cw, ch));
    Some(crate::orient::oriented_size(w, h, orientation))
}

/// Forwards progress into a sub-range and drops previews (the picture was already shown).
struct Stage<'a> {
    inner: &'a dyn ProgressSink,
    base: u8,
    span: u8,
}

impl ProgressSink for Stage<'_> {
    fn progress(&self, percent: u8) {
        self.inner.progress(self.base + (u16::from(percent.min(100)) * u16::from(self.span) / 100) as u8);
    }
    fn preview(&self, _preview: Preview<'_>) {}
    fn log(&self, message: &str) {
        self.inner.log(message);
    }
    fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }
}

fn convert(
    heif: &Heif,
    data: &[u8],
    config: &ResolvedConfig,
    target: ImageFormat,
    sink: &dyn ProgressSink,
) -> Result<Option<OutputMeta>, CodecError> {
    let pic = decode_picture(heif, config.thread_budget(), &Stage { inner: sink, base: 2, span: 38 })?;
    if sink.is_cancelled() {
        return Err(CodecError::Cancelled);
    }
    let img = pic.first();
    preview::emit(sink, img, 1, config.preview_long_edge());
    let flatten = target == ImageFormat::Jpeg && pic.has_alpha();
    let binary_alpha = target == ImageFormat::Gif && img.pixels().any(|px| !matches!(px[3], 0 | 255));
    if binary_alpha && config.output_mode() == OutputMode::Overwrite {
        return Err(CodecError::Unsupported(
            "GIF uses on/off transparency. Choose Beside to keep the original.".into(),
        ));
    }
    if flatten && config.output_mode() == OutputMode::Overwrite {
        return Err(CodecError::Unsupported(
            "JPEG replaces transparency with white. Choose Beside to keep the transparent original.".into(),
        ));
    }
    if FormatChoice::from_config(config) == FormatChoice::Pdf {
        let pdf = crate::pdf_export::encode_rgba(img)?;
        let (w, h) = img.dimensions();
        let mut meta = OutputMeta::bytes(pdf, "pdf").with_dimensions(w, h);
        meta.transformed = true;
        sink.progress(100);
        return Ok(Some(meta));
    }
    let png = intermediate_png(&pic, config.metadata())?;
    sink.progress(45);
    let choice = match target {
        ImageFormat::WebP => FormatChoice::WebP,
        ImageFormat::Jxl => FormatChoice::Jxl,
        ImageFormat::Jpeg => FormatChoice::Jpeg,
        ImageFormat::Png => FormatChoice::Png,
        ImageFormat::Gif => FormatChoice::Gif,
        _ => FormatChoice::Avif,
    };
    // The host passes no preview edge on (the picture was already shown) but keeps the thread
    // budget; a HEIC that is itself an embedded picture passes its size bound and orientation on.
    let embedded_config = config.clone().with(FORMAT.key, ParamValue::Enum(choice.option_index()));
    let request = EmbeddedRequest {
        data: &png,
        name_hint: "image.png",
        config: &embedded_config,
        allow_format_change: true,
        max_dimensions: config.max_dimensions(),
        preserve_orientation_tag: config.preserve_orientation_tag(),
        ..Default::default()
    };
    let result = host::host().compress_embedded(request, &Stage { inner: sink, base: 45, span: 54 })?;
    // The size the encoder reports: smaller than the picture when it was fitted to a bound.
    let (out, extension, size, reported_score) = match result {
        Some(r) => {
            let size = r.width.zip(r.height);
            (r.data, r.extension, size, r.ssimulacra2)
        }
        // Nothing beat the intermediate PNG: it is the answer when PNG was asked for.
        None if target == ImageFormat::Png => (png, "png".to_owned(), Some(img.dimensions()), Some(100.0)),
        None => return Ok(None),
    };
    if ImageFormat::from_extension(&extension) != Some(target) {
        return Ok(None);
    }
    let resized = crate::resize::Request::read(config).plan(img.dimensions()).is_some();
    if resized && size.is_none_or(|s| s == img.dimensions()) {
        return Ok(None);
    }
    let transformed = resized || FormatChoice::from_config(config).explicit();
    if !transformed && out.len() >= data.len() {
        return Ok(None);
    }
    // The intermediate PNG is lossless. The worker has already compared the encoded
    // picture against those same pixels, including any resize. Use that score in the CLI.
    #[cfg(all(feature = "compact", not(feature = "engine-native")))]
    let score = reported_score;
    #[cfg(any(not(feature = "compact"), feature = "engine-native"))]
    let score = {
        let format = match extension.as_str() {
            "png" => Some(ImageFormat::Png),
            "gif" => Some(ImageFormat::Gif),
            "webp" => Some(ImageFormat::WebP),
            "jxl" => Some(ImageFormat::Jxl),
            "jpg" | "jpeg" => Some(ImageFormat::Jpeg),
            _ => None,
        };
        let decoded = match format {
            Some(f) => decode::decode(f, &out, DecodeOptions::FIRST_FRAME).ok().map(|d| d.0),
            // AVIF decoding needs the AV1 engine, which builds without engines do not have.
            #[cfg(feature = "engine-native")]
            None => crate::engine::decode_avif(&out, config.thread_budget()).ok(),
            #[cfg(not(feature = "engine-native"))]
            None => None,
        };
        // Scored against the decoded HEIC when the size is unchanged; a fitted picture keeps the
        // encoder's score against its resampled reference.
        decoded
            .and_then(|mut d| {
                d.bake_orientation();
                (d.first().dimensions() == img.dimensions())
                    .then(|| crate::quality::ssimulacra2_threads(img, d.first(), config.thread_budget()))
            })
            .or(reported_score)
    };
    let mut meta = OutputMeta::bytes(out, extension);
    if flatten {
        meta = meta.with_note("JPEG replaced transparency with white.");
    }
    if binary_alpha {
        meta = meta.with_note("GIF made pixels below 50% opacity transparent and the rest opaque.");
    }
    meta.transformed = transformed;
    if let Some((w, h)) = size {
        meta = meta.with_dimensions(w, h);
    }
    if let Some(s) = score {
        meta = meta.with_ssimulacra2(s);
    }
    sink.progress(100);
    Ok(Some(meta))
}

/// A quickly compressed PNG carrying the profile and (Keep mode) the metadata.
fn intermediate_png(pic: &Picture, mode: MetadataMode) -> Result<Vec<u8>, CodecError> {
    let img = pic.first();
    let mut info = png::Info::with_size(img.width(), img.height());
    info.color_type = png::ColorType::Rgba;
    info.bit_depth = png::BitDepth::Eight;
    info.icc_profile = pic.meta.icc.as_deref().map(std::borrow::Cow::Borrowed);
    let exif = pic.meta.exif_for_output(mode, true);
    info.exif_metadata = exif.as_deref().map(std::borrow::Cow::Borrowed);
    let mut out = Vec::with_capacity(img.as_raw().len() / 2);
    {
        let mut enc = png::Encoder::with_info(&mut out, info).map_err(png_error)?;
        enc.set_compression(png::Compression::Fastest);
        let mut writer = enc.write_header().map_err(png_error)?;
        if let Some(xmp) = pic.meta.xmp_for_output(mode) {
            writer
                .write_chunk(png::chunk::ChunkType(*b"iTXt"), &crate::container::png::xmp_itxt(xmp))
                .map_err(png_error)?;
        }
        writer.write_image_data(img.as_raw()).map_err(png_error)?;
        writer.finish().map_err(png_error)?;
    }
    Ok(out)
}

fn png_error(e: png::EncodingError) -> CodecError {
    CodecError::Other(format!("intermediate PNG: {e}"))
}

/// The coded tiles of an image item and the grid layout if it is derived.
fn tiles(heif: &Heif, id: u32) -> Result<(Vec<&Item>, Option<Grid>), CodecError> {
    let item = heif.item(id).ok_or_else(|| CodecError::Corrupt("HEIF references a missing item".into()))?;
    match &item.kind {
        b"hvc1" => Ok((vec![item], None)),
        b"grid" => {
            let (grid, tiles) = heif.grid_tiles(id, b"hvc1")?;
            Ok((tiles, Some(grid)))
        }
        other => Err(CodecError::Unsupported(format!(
            "HEIF images of type '{}' are not converted",
            String::from_utf8_lossy(other).trim()
        ))),
    }
}

/// Parameter sets (VPS/SPS/PPS) of an `hvcC` record in Annex B form, and the NAL length size.
fn parameter_sets(cfg: &[u8]) -> Result<(Vec<u8>, usize), CodecError> {
    let truncated = || CodecError::Corrupt("HEVC parameter sets are truncated".into());
    if cfg.len() < 23 {
        return Err(CodecError::Corrupt("HEVC decoder configuration is truncated".into()));
    }
    let length_size = usize::from(cfg[21] & 3) + 1;
    let mut out = Vec::new();
    let mut at = 23;
    for _ in 0..cfg[22] {
        let n = cfg.get(at + 1..at + 3).ok_or_else(truncated)?;
        let count = u16::from_be_bytes([n[0], n[1]]);
        at += 3;
        for _ in 0..count {
            let l = cfg.get(at..at + 2).ok_or_else(truncated)?;
            let len = usize::from(u16::from_be_bytes([l[0], l[1]]));
            let nal = cfg.get(at + 2..at + 2 + len).ok_or_else(truncated)?;
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
            at += 2 + len;
        }
    }
    Ok((out, length_size))
}

/// Converts tiles to an Annex B HEVC stream: parameter sets from `hvcC` before each tile's NAL
/// units, which are length-prefixed in the file.
fn annex_b(heif: &Heif, tiles: &[&Item]) -> Result<Vec<u8>, CodecError> {
    let mut configs: HashMap<u32, (Vec<u8>, usize)> = HashMap::new();
    let mut out = Vec::new();
    for item in tiles {
        let (sets, length_size) = match configs.entry(item.id) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => {
                let cfg = heif
                    .property(item.id, b"hvcC")
                    .ok_or_else(|| CodecError::Corrupt("HEVC tile has no decoder configuration".into()))?;
                e.insert(parameter_sets(cfg)?)
            }
        };
        let length_size = *length_size;
        out.extend_from_slice(sets);
        let mut p = 0;
        let d = &item.data;
        while p < d.len() {
            let l = d.get(p..p + length_size).ok_or_else(|| CodecError::Corrupt("HEVC data is truncated".into()))?;
            let len = l.iter().fold(0usize, |acc, &b| (acc << 8) | usize::from(b));
            let nal = d
                .get(p + length_size..p + length_size + len)
                .ok_or_else(|| CodecError::Corrupt("HEVC data is truncated".into()))?;
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
            p += length_size + len;
        }
    }
    Ok(out)
}

fn scale_filter(nclx: Option<(u16, u16, u16, bool)>, gray: bool) -> String {
    let matrix = match nclx.map(|n| n.2) {
        Some(1) => "bt709",
        Some(5 | 6) => "smpte170m",
        Some(9 | 10) => "bt2020",
        Some(4) => "fcc",
        Some(7) => "smpte240m",
        _ => "auto",
    };
    let range = match nclx.map(|n| n.3) {
        Some(true) => "full",
        Some(false) => "limited",
        None => "auto",
    };
    let format = if gray { "gray" } else { "rgba" };
    format!(
        "scale=in_color_matrix={matrix}:in_range={range}:out_range=full:flags=accurate_rnd+full_chroma_int,format={format}"
    )
}

static RUN: AtomicU64 = AtomicU64::new(0);

/// Decodes the tiles of `id` with FFmpeg, on at most `threads` threads, into one plane (RGBA or
/// gray) of the item's size.
fn decode_item(
    heif: &Heif,
    id: u32,
    gray: bool,
    threads: usize,
    sink: &dyn ProgressSink,
) -> Result<(u32, u32, Vec<u8>), CodecError> {
    let (tiles, grid) = tiles(heif, id)?;
    let first = tiles.first().ok_or_else(|| CodecError::Corrupt("HEIF grid has no tiles".into()))?.id;
    let (tw, th) = heif.ispe(first).ok_or_else(|| CodecError::Corrupt("HEVC tile has no size".into()))?;
    limits::check_dimensions(tw, th)?;
    let (w, h) = match grid {
        Some(g) => {
            container::heif::grid_fits(&g, tw, th)?;
            (g.width, g.height)
        }
        None => (tw, th),
    };
    limits::check_dimensions(w, h)?;
    let channels = if gray { 1 } else { 4 };
    // FFmpeg's raw output is read whole, then assembled into the plane.
    let decoded = u64::from(tw) * u64::from(th) * tiles.len() as u64 + u64::from(w) * u64::from(h);
    if decoded * channels as u64 > limits::MAX_WORKING_BYTES {
        return Err(CodecError::LimitExceeded(format!(
            "decoding this {:.0} MP image needs about {} MB; the limit is {} MB",
            f64::from(w) * f64::from(h) / 1e6,
            (decoded * channels as u64) >> 20,
            limits::MAX_WORKING_BYTES >> 20
        )));
    }
    let stream = annex_b(heif, &tiles)?;
    let dir = host::host().scratch_dir();
    std::fs::create_dir_all(&dir)?;
    let run = RUN.fetch_add(1, Ordering::Relaxed);
    let src = dir.join(format!("heic-{}-{run}.hevc", std::process::id()));
    let dst = dir.join(format!("heic-{}-{run}.raw", std::process::id()));
    let _cleanup = Cleanup(vec![src.clone(), dst.clone()]);
    std::fs::File::create(&src)?.write_all(&stream)?;
    let frame = tw as usize * th as usize * channels;
    let invocation = ToolInvocation {
        read_paths: vec![src.clone()],
        write_dirs: vec![dir.clone()],
        memory_limit: Some(FFMPEG_MEMORY),
        stall_timeout: Duration::from_secs(60),
        total_timeout: Some(Duration::from_secs(120 + (frame * tiles.len() / 4_000_000) as u64)),
        ..ToolInvocation::new("ffmpeg")
    }
    .args(["-hide_banner", "-nostdin", "-nostats", "-loglevel", "error", "-y"])
    .args(["-filter_threads", &threads.max(1).to_string(), "-threads", &threads.max(1).to_string()])
    .args(["-f", "hevc", "-i"])
    .arg(src.as_os_str())
    .args(["-fps_mode", "passthrough", "-vf"])
    .arg(scale_filter(heif.nclx(first).or_else(|| heif.nclx(id)), gray))
    .args(["-f", "rawvideo"])
    .arg(dst.as_os_str());
    let out = host::host().run_tool(&invocation, sink, None)?;
    if sink.is_cancelled() {
        return Err(CodecError::Cancelled);
    }
    if out.exit_code != 0 {
        let text = String::from_utf8_lossy(&out.stderr);
        let summary: String = text.lines().filter(|l| !l.trim().is_empty()).take(3).collect::<Vec<_>>().join("; ");
        return Err(CodecError::Tool(format!("FFmpeg could not decode the HEVC image: {summary}")));
    }
    let raw = read_exact(&dst, frame * tiles.len())?;
    let mut plane = decode::buffer::<u8>(w as usize * h as usize * channels)?;
    let columns = grid.map_or(1, |g| g.columns);
    for (i, tile) in raw.chunks_exact(frame).enumerate() {
        let (gx, gy) = ((i as u32 % columns) * tw, (i as u32 / columns) * th);
        if gx >= w || gy >= h {
            continue;
        }
        let copy_w = tw.min(w - gx) as usize * channels;
        for row in 0..th.min(h - gy) as usize {
            let src_at = row * tw as usize * channels;
            let dst_at = ((gy as usize + row) * w as usize + gx as usize) * channels;
            plane[dst_at..dst_at + copy_w].copy_from_slice(&tile[src_at..src_at + copy_w]);
        }
    }
    Ok((w, h, plane))
}

fn read_exact(path: &Path, expected: usize) -> Result<Vec<u8>, CodecError> {
    let data = std::fs::read(path)?;
    if data.len() != expected {
        return Err(CodecError::Corrupt(format!(
            "HEVC decoding produced {} bytes instead of {expected}; the image is damaged",
            data.len()
        )));
    }
    Ok(data)
}

struct Cleanup(Vec<PathBuf>);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for p in &self.0 {
            // A file that was never created is fine; anything else left behind is removed with
            // the host's scratch directory.
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Decodes the primary image to display orientation with its metadata.
fn decode_picture(heif: &Heif, threads: usize, sink: &dyn ProgressSink) -> Result<Picture, CodecError> {
    let primary = heif.primary;
    let (w, h, mut rgba) = decode_item(heif, primary, false, threads, sink)?;
    sink.progress(70);
    if let Some(alpha_id) = heif.alpha_of(primary) {
        let (aw, ah, alpha) = decode_item(heif, alpha_id, true, threads, sink)?;
        if (aw, ah) == (w, h) {
            for (px, a) in rgba.chunks_exact_mut(4).zip(alpha) {
                px[3] = a;
            }
        }
    }
    let (crop, orientation) = heif.transforms(primary, w, h)?;
    let mut img = RgbaImage::from_raw(w, h, rgba).ok_or_else(|| CodecError::Corrupt("HEIF size mismatch".into()))?;
    if let Some([x, y, cw, ch]) = crop {
        img = image::imageops::crop_imm(&img, x, y, cw, ch).to_image();
    }
    let mut meta = Metadata::new();
    if let Some(profile) = heif.icc() {
        meta.set_icc(profile.to_vec());
    } else if let Some((primaries, transfer, _, _)) = heif.nclx(primary) {
        meta.icc = icc::from_cicp(primaries, transfer);
    }
    let (exif, xmp) = heif.metadata();
    if let Some(e) = exif {
        meta.set_exif(e);
    }
    meta.xmp = xmp.map(<[u8]>::to_vec);
    meta.orientation = orientation;
    let mut pic = Picture::still(img, meta);
    pic.bake_orientation();
    sink.progress(100);
    Ok(pic)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::heif::{build, make_box};
    use lighter_plugin_sdk::OutputData;

    fn hvcc(length_size: u8, nals: &[(u8, &[u8])]) -> Vec<u8> {
        let mut b = vec![1u8; 21];
        b.push(0xFC | (length_size - 1));
        b.push(nals.len() as u8);
        for (kind, nal) in nals {
            b.push(*kind);
            b.extend_from_slice(&1u16.to_be_bytes());
            b.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            b.extend_from_slice(nal);
        }
        make_box(b"hvcC", &b)
    }

    #[test]
    fn annex_b_prefixes_parameter_sets_and_converts_lengths() {
        let coded = [&[0, 0, 0, 3][..], &[0x26, 1, 2], &[0, 0, 0, 2], &[0x02, 9]].concat();
        let heif = build::single(
            b"heic",
            b"hvc1",
            coded,
            vec![hvcc(4, &[(32, &[0x40, 1]), (33, &[0x42, 2])]), build::ispe(8, 8)],
        );
        let s = annex_b(&heif, &[heif.item(1).unwrap()]).unwrap();
        assert_eq!(
            s,
            [&[0, 0, 0, 1, 0x40, 1][..], &[0, 0, 0, 1, 0x42, 2], &[0, 0, 0, 1, 0x26, 1, 2], &[0, 0, 0, 1, 0x02, 9]]
                .concat()
        );
        let broken = build::single(b"heic", b"hvc1", vec![0, 0, 0, 9, 1], vec![hvcc(4, &[]), build::ispe(8, 8)]);
        assert!(matches!(annex_b(&broken, &[broken.item(1).unwrap()]), Err(CodecError::Corrupt(_))));
    }

    #[test]
    fn filter_follows_nclx() {
        assert_eq!(
            scale_filter(Some((12, 13, 6, true)), false),
            "scale=in_color_matrix=smpte170m:in_range=full:out_range=full:flags=accurate_rnd+full_chroma_int,format=rgba"
        );
        assert!(scale_filter(None, true).contains("in_color_matrix=auto:in_range=auto"));
    }

    fn exif_heif() -> Vec<u8> {
        let coded = [&[0, 0, 0, 2][..], &[0x26, 1]].concat();
        let mut heif = build::single(b"heic", b"hvc1", coded, vec![hvcc(4, &[(32, &[0x40, 1])]), build::ispe(64, 48)]);
        heif.add_metadata(Some(&crate::meta::tests::sample_exif(1)), Some(b"<x:xmpmeta/>"));
        heif.write()
    }

    fn run(data: &[u8], cfg: &ResolvedConfig) -> Result<OutputMeta, CodecError> {
        let dir = tempfile::tempdir().unwrap();
        let input = InputSource::from_bytes("photo.heic", data.to_vec(), dir.path());
        compress(&input, cfg, &lighter_plugin_sdk::NullSink)
    }

    fn cfg(intensity: u16, format: FormatChoice) -> ResolvedConfig {
        ResolvedConfig::new()
            .with("intensity", ParamValue::Enum(intensity))
            .with("format", ParamValue::Enum(format.option_index()))
    }

    #[test]
    fn keep_and_lossless_rewrite_the_container_only() {
        let src = exif_heif();
        for c in [cfg(1, FormatChoice::Keep), cfg(0, FormatChoice::Auto)] {
            let out = run(&src, &c).unwrap();
            assert_eq!(out.extension, "heic");
            let OutputData::Bytes(b) = &out.data else { panic!("bytes expected") };
            let heif = Heif::parse(b).unwrap();
            assert_eq!(heif.metadata(), (None, None), "Strip removes Exif and XMP");
            assert_eq!(
                heif.item(heif.primary).unwrap().data,
                [&[0, 0, 0, 2][..], &[0x26, 1]].concat(),
                "coded image untouched"
            );
            assert_eq!((out.width, out.height), (Some(64), Some(48)));
        }
        let note = &run(&src, &cfg(0, FormatChoice::Auto)).unwrap().notes;
        assert!(note.iter().any(|n| n.contains("Lossless")), "{note:?}");
        for format in [FormatChoice::Avif, FormatChoice::Jpeg] {
            let err = run(&src, &cfg(0, format)).unwrap_err();
            assert!(err.message().contains("Balanced"));
        }
    }

    #[test]
    fn rewrites_report_the_displayed_size() {
        // Coded 64×48, turned a quarter by `irot`: shown 48×64.
        let coded = [&[0, 0, 0, 2][..], &[0x26, 1]].concat();
        let props = vec![hvcc(4, &[(32, &[0x40, 1])]), build::ispe(64, 48), make_box(b"irot", &[1])];
        let src = build::single(b"heic", b"hvc1", coded, props).write();
        let out = run(&src, &cfg(1, FormatChoice::Keep)).unwrap();
        assert_eq!((out.width, out.height), (Some(48), Some(64)));
    }

    #[test]
    fn damaged_heif_is_corrupt() {
        let src = exif_heif();
        assert!(matches!(run(&src[..src.len() / 2], &cfg(1, FormatChoice::Keep)), Err(CodecError::Corrupt(_))));
    }
}

/// HEIC conversion through the bundled FFmpeg with a host double that runs it directly and
/// routes the intermediate PNG to this crate's own engines.
#[cfg(all(test, feature = "engine-native"))]
mod ffmpeg_tests {
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::Once;

    use lighter_plugin_sdk::common::reserved;
    use lighter_plugin_sdk::host::{EmbeddedResult, HostServices, HwVideoPermit, ToolOutput};
    use lighter_plugin_sdk::{OutputData, ParamValue};

    use super::*;
    use crate::container::heif::{build, make_box};

    fn ffmpeg() -> PathBuf {
        let dir = std::env::var_os("LIGHTER_TOOLS_DIR").expect("LIGHTER_TOOLS_DIR names the bundled tools");
        PathBuf::from(dir).join("ffmpeg").join(if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" })
    }

    struct TestHost {
        scratch: PathBuf,
    }

    impl HostServices for TestHost {
        fn compress_embedded(
            &self,
            request: EmbeddedRequest<'_>,
            sink: &dyn ProgressSink,
        ) -> Result<Option<EmbeddedResult>, CodecError> {
            let dir = tempfile::tempdir()?;
            let input = InputSource::from_bytes(request.name_hint, request.data.to_vec(), dir.path());
            // As lighter-core's host: the bound reaches the codec as reserved keys, and an
            // already optimal answer means nothing smaller.
            let mut config = request.config.clone();
            if let Some((w, h)) = request.max_dimensions {
                config.set(reserved::MAX_WIDTH, ParamValue::Number(f64::from(w)));
                config.set(reserved::MAX_HEIGHT, ParamValue::Number(f64::from(h)));
            }
            let out = match crate::engine::compress(ImageFormat::Png, &input, &config, sink) {
                Err(CodecError::AlreadyOptimal(_)) => return Ok(None),
                other => other?,
            };
            let OutputData::Bytes(data) = out.data else { return Ok(None) };
            Ok((data.len() < request.data.len()).then(|| EmbeddedResult {
                data,
                extension: out.extension,
                codec_id: "png".into(),
                width: out.width,
                height: out.height,
                ssimulacra2: out.ssimulacra2,
            }))
        }

        fn run_tool(
            &self,
            invocation: &ToolInvocation,
            _sink: &dyn ProgressSink,
            _on_line: Option<&(dyn Fn(&str) + Sync)>,
        ) -> Result<ToolOutput, CodecError> {
            assert_eq!(invocation.tool, "ffmpeg");
            // The jobs here have the default budget of one thread.
            for flag in ["-threads", "-filter_threads"] {
                assert!(invocation.args.windows(2).any(|w| w[0] == flag && w[1] == "1"), "{:?}", invocation.args);
            }
            let out = Command::new(ffmpeg()).args(&invocation.args).stdin(Stdio::null()).output()?;
            Ok(ToolOutput { exit_code: out.status.code().unwrap_or(-1), stdout: out.stdout, stderr: out.stderr })
        }

        fn tool_path(&self, _: &str) -> Option<PathBuf> {
            Some(ffmpeg())
        }

        fn scratch_dir(&self) -> PathBuf {
            self.scratch.clone()
        }

        fn acquire_hw_video(&self) -> HwVideoPermit {
            HwVideoPermit::unlimited()
        }
    }

    /// Encodes `img` with x265 and wraps the stream as a single-item HEIC.
    fn heic_of(img: &RgbaImage) -> Vec<u8> {
        let mut child = Command::new(ffmpeg())
            .args(["-hide_banner", "-loglevel", "error", "-f", "rawvideo", "-pix_fmt", "rgba", "-s"])
            .arg(format!("{}x{}", img.width(), img.height()))
            .args([
                "-i",
                "pipe:0",
                "-frames:v",
                "1",
                "-vf",
                "scale=out_color_matrix=bt601:out_range=full,format=yuv420p",
            ])
            .args(["-c:v", "libx265", "-crf", "14", "-x265-params", "log-level=error"])
            .args(["-color_range", "pc", "-colorspace", "bt470bg", "-f", "hevc", "pipe:1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("bundled FFmpeg starts");
        let mut stdin = child.stdin.take().unwrap();
        let raw = img.as_raw().clone();
        let writer = std::thread::spawn(move || stdin.write_all(&raw));
        let out = child.wait_with_output().unwrap();
        writer.join().unwrap().unwrap();
        assert!(out.status.success());
        let mut nals: Vec<&[u8]> = Vec::new();
        let s = &out.stdout;
        let starts: Vec<usize> =
            (0..s.len().saturating_sub(3)).filter(|&i| s[i..i + 3] == [0, 0, 1]).map(|i| i + 3).collect();
        for (k, &st) in starts.iter().enumerate() {
            let mut end = starts.get(k + 1).map_or(s.len(), |&n| n - 3);
            while end > st && s[end - 1] == 0 {
                end -= 1;
            }
            nals.push(&s[st..end]);
        }
        let kind = |n: &[u8]| (n[0] >> 1) & 0x3F;
        let params: Vec<(u8, &[u8])> =
            nals.iter().filter(|n| (32..=34).contains(&kind(n))).map(|n| (kind(n), *n)).collect();
        let mut coded = Vec::new();
        for n in nals.iter().filter(|n| kind(n) < 32) {
            coded.extend_from_slice(&(n.len() as u32).to_be_bytes());
            coded.extend_from_slice(n);
        }
        let mut cfg = vec![1u8; 21];
        cfg.push(0xFF);
        cfg.push(params.len() as u8);
        for (k, n) in &params {
            cfg.push(*k);
            cfg.extend_from_slice(&1u16.to_be_bytes());
            cfg.extend_from_slice(&(n.len() as u16).to_be_bytes());
            cfg.extend_from_slice(n);
        }
        let colr = make_box(b"colr", &[&b"nclx"[..], &[0, 1, 0, 13, 0, 6, 0x80]].concat());
        let mut heif = build::single(
            b"heic",
            b"hvc1",
            coded,
            vec![make_box(b"hvcC", &cfg), build::ispe(img.width(), img.height()), colr],
        );
        heif.add_metadata(Some(&crate::meta::tests::sample_exif(1)), None);
        heif.write()
    }

    fn scratch() -> PathBuf {
        std::env::temp_dir().join(format!("lighter-heic-test-{}", std::process::id()))
    }

    fn install() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            let _ = host::install_host(Box::new(TestHost { scratch: scratch() }));
        });
    }

    /// Removes the host scratch folder even when an assertion fails.
    struct RemoveScratch;

    impl Drop for RemoveScratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(scratch());
        }
    }

    #[test]
    #[ignore = "needs the bundled FFmpeg named by LIGHTER_TOOLS_DIR"]
    fn heic_converts_through_ffmpeg() {
        install();
        let _cleanup = RemoveScratch;
        let img = RgbaImage::from_fn(160, 112, |x, y| {
            let edge = if (x / 20 + y / 14) % 3 == 0 { 50 } else { 0 };
            image::Rgba([(40 + x) as u8 + edge, (30 + y * 2) as u8, 120 + edge, 255])
        });
        let src = heic_of(&img);
        let heif = Heif::parse(&src).unwrap();
        let pic = decode_picture(&heif, 1, &lighter_plugin_sdk::NullSink).unwrap();
        assert_eq!(pic.first().dimensions(), (160, 112));
        let fidelity = crate::quality::ssimulacra2(&img, pic.first());
        assert!(fidelity > 75.0, "FFmpeg decode scored {fidelity}");
        assert!(pic.meta.icc.is_none(), "sRGB primaries need no profile");

        let dir = tempfile::tempdir().unwrap();
        let input = InputSource::from_bytes("shot.heic", src.clone(), dir.path());
        let config = ResolvedConfig::new().with("format", ParamValue::Enum(FormatChoice::Png.option_index()));
        let out = compress(&input, &config, &lighter_plugin_sdk::NullSink).unwrap();
        assert_eq!(out.extension, "png");
        assert!(out.transformed);
        assert_eq!((out.width, out.height), (Some(160), Some(112)));

        let config = ResolvedConfig::new().with("format", ParamValue::Enum(FormatChoice::Auto.option_index()));
        let out = compress(&input, &config, &lighter_plugin_sdk::NullSink).unwrap();
        // The double routes to the PNG codec, which converts to the requested AVIF.
        assert_eq!(out.extension, "avif");
        let OutputData::Bytes(b) = &out.data else { panic!("bytes expected") };
        assert!(b.len() < src.len());
        let back = crate::engine::decode_avif(b, 2).unwrap();
        assert!(crate::quality::ssimulacra2(pic.first(), back.first()) >= 82.0);
        assert!(out.ssimulacra2.is_some_and(|s| s >= 82.0));
        assert_eq!((out.width, out.height), (Some(160), Some(112)));

        // A HEIC that must fit a bound (four times the picture above, drawn in 4×4 blocks) comes
        // back fitted and reports the fitted size, which is what the host checks, with a score.
        let large = RgbaImage::from_fn(640, 448, |x, y| *img.get_pixel(x / 4, y / 4));
        let large_src = heic_of(&large);
        let large_input = InputSource::from_bytes("large.heic", large_src.clone(), dir.path());
        let bounded = config
            .clone()
            .with(reserved::MAX_WIDTH, ParamValue::Number(160.0))
            .with(reserved::MAX_HEIGHT, ParamValue::Number(160.0));
        let out = compress(&large_input, &bounded, &lighter_plugin_sdk::NullSink).unwrap();
        assert_eq!((out.extension.as_str(), out.width, out.height), ("avif", Some(160), Some(112)), "{:?}", out.notes);
        let OutputData::Bytes(b) = &out.data else { panic!("bytes expected") };
        assert!(b.len() < large_src.len());
        assert_eq!(crate::engine::decode_avif(b, 2).unwrap().first().dimensions(), (160, 112));
        assert!(out.ssimulacra2.is_some_and(|s| s >= 82.0), "{:?}", out.ssimulacra2);
        let left: Vec<_> = std::fs::read_dir(scratch()).unwrap().collect();
        assert!(left.is_empty(), "intermediate streams are removed: {left:?}");
    }
}
