//! End-to-end tests of the raster pipelines on synthetic images.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, Ordering};

use image::RgbaImage;
use lighter_plugin_sdk::common::reserved;
use lighter_plugin_sdk::{
    CodecError, InputSource, OutputData, OutputMeta, ParamValue, Preview, ProgressSink, ResolvedConfig,
};

use super::*;
use crate::meta::exif;

/// Records what a job reports; cancels once progress reaches `cancel_at`.
struct Sink {
    progress: Mutex<Vec<u8>>,
    previews: Mutex<Vec<(u32, u32, usize)>>,
    /// Names of the threads that reported progress.
    threads: Mutex<Vec<String>>,
    last: AtomicU8,
    cancel_at: Option<u8>,
}

impl Sink {
    fn new() -> Self {
        Self {
            progress: Mutex::new(Vec::new()),
            previews: Mutex::new(Vec::new()),
            threads: Mutex::new(Vec::new()),
            last: AtomicU8::new(0),
            cancel_at: None,
        }
    }

    fn cancelling_at(percent: u8) -> Self {
        Self { cancel_at: Some(percent), ..Self::new() }
    }
}

impl ProgressSink for Sink {
    fn progress(&self, percent: u8) {
        self.last.store(percent, Ordering::Relaxed);
        self.progress.lock().unwrap().push(percent);
        self.threads.lock().unwrap().push(std::thread::current().name().unwrap_or_default().to_owned());
    }

    fn preview(&self, preview: Preview<'_>) {
        if let Preview::Rgba { width, height, pixels } = preview {
            self.previews.lock().unwrap().push((width, height, pixels.len()));
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancel_at.is_some_and(|at| self.last.load(Ordering::Relaxed) >= at)
    }
}

const LOSSLESS: u16 = 0;
const BALANCED: u16 = 1;
const AGGRESSIVE: u16 = 2;
const STRIP: u16 = 0;
const KEEP: u16 = 1;

/// Preview edge the tests request, as the UI does for a grid of tiles.
const PREVIEW: u32 = 256;

fn config(intensity: u16, metadata: u16, format: FormatChoice) -> ResolvedConfig {
    ResolvedConfig::new()
        .with("intensity", ParamValue::Enum(intensity))
        .with("metadata", ParamValue::Enum(metadata))
        .with("format", ParamValue::Enum(format.option_index()))
        .with(reserved::PREVIEW_PX, ParamValue::Number(f64::from(PREVIEW)))
        .with(reserved::THREADS, ParamValue::Number(2.0))
}

fn run_with(name: &str, data: &[u8], cfg: &ResolvedConfig, sink: &Sink) -> Result<OutputMeta, CodecError> {
    let dir = tempfile::tempdir().unwrap();
    let input = InputSource::from_bytes(name, data.to_vec(), dir.path());
    // Like the registry: route by content, falling back to the extension for damaged files.
    let format = crate::sniff::detect(data)
        .map(|(f, _)| f)
        .or_else(|| ImageFormat::from_extension(&input.extension()))
        .expect("test files are images or carry a known extension");
    compress(format, &input, cfg, sink)
}

fn run(name: &str, data: &[u8], cfg: &ResolvedConfig) -> OutputMeta {
    let sink = Sink::new();
    let out = run_with(name, data, cfg, &sink).unwrap_or_else(|e| panic!("{name}: {e}"));
    let progress = sink.progress.lock().unwrap();
    assert!(progress.windows(2).all(|w| w[0] <= w[1]), "{name}: progress went backwards: {progress:?}");
    assert_eq!(progress.last(), Some(&100), "{name}: progress did not finish");
    let previews = sink.previews.lock().unwrap();
    assert_eq!(previews.len(), 1, "{name}: expected exactly one preview");
    let (w, h, len) = previews[0];
    assert!(w.max(h) <= PREVIEW && w > 0 && h > 0 && len == (w * h * 4) as usize, "{name}: bad preview {w}x{h}");
    if let (Some(ow), Some(oh)) = (out.width, out.height)
        && ow.max(oh) >= PREVIEW
    {
        // Downscaled to the requested edge, in display orientation.
        assert!(w.max(h) >= PREVIEW - 1, "{name}: preview {w}x{h} is smaller than requested");
        assert_eq!(ow >= oh, w >= h, "{name}: preview {w}x{h} is not oriented like {ow}x{oh}");
    }
    let threads = sink.threads.lock().unwrap();
    assert!(
        threads.iter().all(|t| t.starts_with("lighter-image-")),
        "{name}: progress reported outside the job's thread pool: {threads:?}"
    );
    out
}

fn bytes(out: &OutputMeta) -> &[u8] {
    match &out.data {
        OutputData::Bytes(b) => b,
        OutputData::File(p) => panic!("unexpected file output {p:?}"),
    }
}

fn decode_out(out: &OutputMeta) -> Picture {
    let format = ImageFormat::from_extension(&out.extension).expect("known output extension");
    decode_output(format, bytes(out), true, 2).unwrap_or_else(|e| panic!("output {} decodes: {e}", out.extension))
}

/// Photographic content: smooth light, texture and a few hard edges.
fn photo(w: u32, h: u32, seed: u32) -> RgbaImage {
    let mut state = seed.wrapping_mul(2_654_435_761) | 1;
    RgbaImage::from_fn(w, h, |x, y| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        let noise = (state % 9) as f32 - 4.0;
        let fx = x as f32 / w as f32;
        let fy = y as f32 / h as f32;
        let wave = ((fx * 9.0).sin() * (fy * 7.0).cos()) * 40.0;
        let edge = if (x / 37 + y / 29) % 5 == 0 { 50.0 } else { 0.0 };
        let r = 70.0 + 120.0 * fx + wave + edge + noise;
        let g = 60.0 + 90.0 * fy - wave * 0.5 + noise;
        let b = 140.0 - 60.0 * fx + 40.0 * fy + edge * 0.5 + noise;
        image::Rgba([r.clamp(0.0, 255.0) as u8, g.clamp(0.0, 255.0) as u8, b.clamp(0.0, 255.0) as u8, 255])
    })
}

/// Flat-colour artwork with transparency.
fn graphic(w: u32, h: u32) -> RgbaImage {
    RgbaImage::from_fn(w, h, |x, y| {
        let (cx, cy) = (x as i32 - w as i32 / 2, y as i32 - h as i32 / 2);
        if cx * cx + cy * cy < (h as i32 / 3).pow(2) {
            image::Rgba([230, 80, 40, 255])
        } else if (x / 16 + y / 16) % 2 == 0 {
            image::Rgba([30, 90, 200, 255])
        } else if y < h / 4 {
            image::Rgba([0, 0, 0, 0])
        } else {
            image::Rgba([250, 250, 245, 255])
        }
    })
}

fn display_icc() -> Vec<u8> {
    crate::meta::icc::from_cicp(12, 13).expect("Display P3 profile")
}

const XMP: &[u8] = b"<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF/></x:xmpmeta>";

/// An RGBA PNG written quickly, optionally with ICC, EXIF, text and XMP.
fn png_file(img: &RgbaImage, with_meta: Option<u16>) -> Vec<u8> {
    let mut info = ::png::Info::with_size(img.width(), img.height());
    info.color_type = ::png::ColorType::Rgba;
    info.bit_depth = ::png::BitDepth::Eight;
    let icc = display_icc();
    let exif_block = with_meta.map(crate::meta::tests::sample_exif);
    if with_meta.is_some() {
        info.icc_profile = Some(icc.as_slice().into());
        info.exif_metadata = exif_block.as_deref().map(Into::into);
    }
    let mut out = Vec::new();
    {
        let mut enc = ::png::Encoder::with_info(&mut out, info).unwrap();
        enc.set_compression(::png::Compression::Fastest);
        if with_meta.is_some() {
            enc.add_text_chunk("Comment".into(), "made by a test".into()).unwrap();
        }
        let mut w = enc.write_header().unwrap();
        if with_meta.is_some() {
            w.write_chunk(::png::chunk::ChunkType(*b"iTXt"), &crate::container::png::xmp_itxt(XMP)).unwrap();
        }
        w.write_image_data(img.as_raw()).unwrap();
        w.finish().unwrap();
    }
    out
}

fn jpeg_file(img: &RgbaImage, quality: f32, orientation: Option<u16>) -> Vec<u8> {
    let mut markers: jpeg::Markers = Vec::new();
    if let Some(o) = orientation {
        markers.push((0xE1, container::jpeg::exif_segment(&crate::meta::tests::sample_exif(o))));
        markers.push((0xE1, container::jpeg::xmp_segment(XMP).unwrap()));
        markers.extend(container::jpeg::icc_segments(&display_icc()).into_iter().map(|s| (0xE2, s)));
        markers.push((0xFE, b"a comment".to_vec()));
    }
    jpeg::encode_plain(img, quality, &markers)
}

fn pixels_equal(a: &RgbaImage, b: &RgbaImage) -> bool {
    a.dimensions() == b.dimensions() && a.as_raw() == b.as_raw()
}

#[test]
fn resize_percent_fit_and_center_crop_encode_displayed_pixels() {
    let img = graphic(240, 160);
    let src = png_file(&img, None);
    let base = config(LOSSLESS, STRIP, FormatChoice::Keep);
    let percent = base.clone().with("resize", ParamValue::Enum(1));
    let out = run("art.png", &src, &percent);
    assert!(out.transformed);
    assert_eq!(decode_out(&out).first().dimensions(), (144, 96), "60 percent of both sides");

    let bounds = base.with("resize_width", ParamValue::Number(120.0)).with("resize_height", ParamValue::Number(160.0));
    let fit = bounds.clone().with("resize", ParamValue::Enum(2));
    let out = run("art.png", &src, &fit);
    assert!(out.transformed);
    assert_eq!(decode_out(&out).first().dimensions(), (120, 80));
    let rotated = run("turned.png", &png_file(&img, Some(6)), &fit);
    assert_eq!(decode_out(&rotated).first().dimensions(), (107, 160), "Fit uses the display orientation");

    let crop = bounds.with("resize", ParamValue::Enum(3));
    let out = run("art.png", &src, &crop);
    assert!(out.transformed);
    let expected = image::imageops::crop_imm(&img, 60, 0, 120, 160).to_image();
    assert!(pixels_equal(&expected, decode_out(&out).first()), "remove equal margins from both sides");

    let solver = crop.with(reserved::SCALE, ParamValue::Number(0.5));
    let out = run("art.png", &src, &solver);
    assert!(out.transformed);
    assert_eq!(decode_out(&out).first().dimensions(), (60, 80));
}

#[test]
fn resize_smaller_only_and_explicit_larger_outputs() {
    let img = graphic(80, 60);
    let src = png_file(&img, None);
    let percent = config(LOSSLESS, STRIP, FormatChoice::Keep)
        .with("resize", ParamValue::Enum(1))
        .with("resize_percent", ParamValue::Number(200.0));
    let out = run("art.png", &src, &percent);
    assert!(!out.transformed);
    assert_eq!(decode_out(&out).first().dimensions(), (80, 60));
    let larger = percent.with("smaller_only", ParamValue::Bool(false));
    let out = run("art.png", bytes(&out), &larger);
    assert!(out.transformed);
    assert_eq!(decode_out(&out).first().dimensions(), (160, 120));

    let fit = config(LOSSLESS, STRIP, FormatChoice::Keep)
        .with("resize", ParamValue::Enum(2))
        .with("resize_width", ParamValue::Number(16_384.0))
        .with("resize_height", ParamValue::Number(16_384.0))
        .with("smaller_only", ParamValue::Bool(false));
    let huge = png_file(&graphic(32, 32), None);
    assert!(matches!(run_with("small.png", &huge, &fit, &Sink::new()), Err(CodecError::LimitExceeded(_))));
}

#[test]
fn png_lossless_is_bit_exact_and_smaller() {
    let img = graphic(240, 160);
    let src = png_file(&img, None);
    let out = run("art.png", &src, &config(LOSSLESS, STRIP, FormatChoice::Auto));
    assert_eq!(out.extension, "png");
    assert!(bytes(&out).len() < src.len(), "{} !< {}", bytes(&out).len(), src.len());
    assert!(pixels_equal(decode_out(&out).first(), &img));
    assert_eq!(out.ssimulacra2, Some(100.0));
    assert_eq!((out.width, out.height), (Some(240), Some(160)));
}

#[cfg(feature = "engine-gpl")]
#[test]
fn png_balanced_and_aggressive_meet_their_scores() {
    let img = photo(256, 192, 3);
    let src = png_file(&img, None);
    let balanced = run("photo.png", &src, &config(BALANCED, STRIP, FormatChoice::Auto));
    let aggressive = run("photo.png", &src, &config(AGGRESSIVE, STRIP, FormatChoice::Auto));
    for (out, floor) in [(&balanced, 82.0), (&aggressive, 65.0)] {
        assert_eq!(out.extension, "png");
        assert!(bytes(out).len() < src.len());
        let measured = quality::ssimulacra2(&img, decode_out(out).first());
        assert!(measured >= floor, "measured {measured} below {floor}");
        assert!((measured - out.ssimulacra2.unwrap()).abs() < 0.01 || out.ssimulacra2 == Some(100.0));
    }
    assert!(bytes(&aggressive).len() <= bytes(&balanced).len());
}

#[test]
fn jpeg_lossless_transcode_keeps_pixels() {
    let img = photo(320, 240, 5);
    let src = jpeg_file(&img, 92.0, None);
    let out = run("photo.jpg", &src, &config(LOSSLESS, STRIP, FormatChoice::Auto));
    assert_eq!(out.extension, "jpg");
    assert!(bytes(&out).len() < src.len());
    let before = decode::decode_jpeg_pixels(&src, 320, 240).unwrap();
    let after = decode::decode_jpeg_pixels(bytes(&out), 320, 240).unwrap();
    assert!(pixels_equal(&before, &after));
}

#[test]
fn jpeg_lossy_modes_meet_their_scores() {
    let img = photo(320, 240, 7);
    let src = jpeg_file(&img, 96.0, None);
    let reference = decode::decode_jpeg_pixels(&src, 320, 240).unwrap();
    let balanced = run("photo.jpeg", &src, &config(BALANCED, STRIP, FormatChoice::Auto));
    let aggressive = run("photo.jpeg", &src, &config(AGGRESSIVE, STRIP, FormatChoice::Auto));
    assert_eq!(balanced.extension, "jpeg", "the input's extension spelling is kept");
    for (out, floor) in [(&balanced, 82.0), (&aggressive, 65.0)] {
        let measured = quality::ssimulacra2(&reference, decode_out(out).first());
        assert!(measured >= floor, "measured {measured} below {floor}");
    }
    assert!(bytes(&aggressive).len() < bytes(&balanced).len());
    assert!(
        bytes(&balanced).len() < src.len() * 3 / 4,
        "balanced saved too little: {} of {}",
        bytes(&balanced).len(),
        src.len()
    );
}

#[test]
fn jpeg_strip_removes_gps_keeps_icc_and_orientation() {
    let img = photo(64, 48, 9);
    let src = jpeg_file(&img, 90.0, Some(6));
    for intensity in [LOSSLESS, BALANCED] {
        let out = run("cam.jpg", &src, &config(intensity, STRIP, FormatChoice::Auto));
        let info = container::jpeg::parse(bytes(&out)).unwrap();
        let meta = info.metadata();
        assert_eq!(meta.icc.as_deref(), Some(display_icc().as_slice()), "ICC kept");
        assert!(meta.xmp.is_none(), "XMP removed");
        assert!(!info.segments.iter().any(|s| s.marker == 0xFE), "comment removed");
        if let Some(e) = &meta.exif {
            assert!(!exif::has_gps(e), "GPS removed");
            assert!(exif::is_minimal(e), "only orientation is left");
        }
        // Displayed upright either way: the tag is kept, or the pixels were rotated.
        let shown = crate::orient::oriented_size(info.width, info.height, meta.orientation);
        assert_eq!(shown, (48, 64), "intensity {intensity}: orientation lost");
    }
}

#[test]
fn jpeg_keep_preserves_metadata() {
    let img = photo(64, 48, 9);
    let src = jpeg_file(&img, 90.0, Some(6));
    let out = run("cam.jpg", &src, &config(LOSSLESS, KEEP, FormatChoice::Auto));
    let info = container::jpeg::parse(bytes(&out)).unwrap();
    let meta = info.metadata();
    assert!(meta.exif.as_deref().is_some_and(exif::has_gps));
    assert_eq!(meta.orientation, 6);
    assert_eq!(meta.xmp.as_deref(), Some(XMP));
    assert!(info.segments.iter().any(|s| s.marker == 0xFE));
}

#[test]
fn png_strip_keeps_icc_and_orientation_only() {
    let img = graphic(96, 64);
    let src = png_file(&img, Some(8));
    let out = run("meta.png", &src, &config(LOSSLESS, STRIP, FormatChoice::Auto));
    let chunks = container::png::chunks(bytes(&out)).unwrap();
    let names: Vec<[u8; 4]> = chunks.iter().map(|c| c.name).collect();
    assert!(names.contains(b"iCCP"));
    assert!(!names.contains(b"tEXt") && !names.contains(b"iTXt") && !names.contains(b"zTXt"));
    let exif_chunk = chunks.iter().find(|c| &c.name == b"eXIf").expect("orientation kept");
    assert!(exif::is_minimal(exif_chunk.data) && !exif::has_gps(exif_chunk.data));
    assert_eq!(exif::orientation(exif_chunk.data), Some(8));
    let decoded = decode::decode_png(bytes(&out), DecodeOptions::FULL).unwrap();
    assert_eq!(decoded.picture.meta.icc.as_deref(), Some(display_icc().as_slice()));
    assert!(pixels_equal(decoded.picture.first(), &img));
}

#[test]
fn conversions_follow_format() {
    let photo_png = png_file(&photo(200, 150, 11), None);
    let art_png = png_file(&graphic(200, 150), None);

    let webp = run("p.png", &photo_png, &config(BALANCED, STRIP, FormatChoice::WebP));
    assert_eq!(webp.extension, "webp");
    assert!(webp.ssimulacra2.unwrap() >= 82.0);

    let webp_exact = run("a.png", &art_png, &config(LOSSLESS, STRIP, FormatChoice::WebP));
    assert_eq!(webp_exact.extension, "webp");
    assert!(pixels_equal(decode_out(&webp_exact).first(), &graphic(200, 150)));

    let jxl_exact = run("a.png", &art_png, &config(LOSSLESS, STRIP, FormatChoice::Jxl));
    assert_eq!(jxl_exact.extension, "jxl");
    assert!(pixels_equal(decode_out(&jxl_exact).first(), &graphic(200, 150)));

    let avif = run("p.png", &photo_png, &config(BALANCED, STRIP, FormatChoice::Avif));
    assert_eq!(avif.extension, "avif");
    let measured = quality::ssimulacra2(&photo(200, 150, 11), decode_out(&avif).first());
    assert!(measured >= 82.0, "AVIF scored {measured}");

    let opaque = png_file(&photo(64, 64, 1), None);
    for format in [FormatChoice::Jpeg, FormatChoice::Avif] {
        let err = run_with("o.png", &opaque, &config(LOSSLESS, STRIP, format), &Sink::new()).unwrap_err();
        assert!(err.message().contains("Balanced"), "{err:?}");
    }
    let jpeg = run("o.png", &opaque, &config(BALANCED, STRIP, FormatChoice::Jpeg));
    assert_eq!(jpeg.extension, "jpg");
}

#[test]
fn explicit_jpeg_handles_transparency_and_larger_output() {
    let cfg = config(BALANCED, STRIP, FormatChoice::Jpeg);
    for (alpha, expected) in [(0, 255u8), (128, 127), (255, 0)] {
        let src = png_file(&RgbaImage::from_pixel(2, 2, image::Rgba([0, 0, 0, alpha])), None);
        let out = run("small.png", &src, &cfg);
        assert_eq!(out.extension, "jpg");
        assert!(out.transformed && bytes(&out).len() > src.len());
        assert_eq!(out.notes.iter().any(|n| n.contains("white")), alpha < 255);
        let decoded = decode_out(&out);
        assert!(decoded.first().pixels().all(|px| px.0[..3].iter().all(|c| c.abs_diff(expected) <= 2)));
        if alpha < 255 {
            let overwrite = cfg.clone().with("output", ParamValue::Enum(1));
            let err = run_with("small.png", &src, &overwrite, &Sink::new()).unwrap_err();
            assert!(err.message().contains("Beside"), "{err:?}");
        }
    }
}

#[test]
fn explicit_png_from_jpeg_keeps_decoded_pixels() {
    let src = jpeg_file(&photo(160, 120, 1), 85.0, None);
    let reference = decode::decode_jpeg_pixels(&src, 160, 120).unwrap();
    for intensity in [LOSSLESS, BALANCED] {
        let out = run("photo.jpg", &src, &config(intensity, STRIP, FormatChoice::Png));
        assert_eq!(out.extension, "png");
        assert!(out.transformed && bytes(&out).len() > src.len());
        assert!(pixels_equal(decode_out(&out).first(), &reference));
    }
}

#[test]
fn jpeg_to_jxl_is_lossless_recompression() {
    let img = photo(256, 192, 13);
    let src = jpeg_file(&img, 90.0, None);
    let out = run("photo.jpg", &src, &config(LOSSLESS, KEEP, FormatChoice::Jxl));
    assert_eq!(out.extension, "jxl");
    assert!(bytes(&out).len() < src.len() * 9 / 10, "{} vs {}", bytes(&out).len(), src.len());
    let rebuilt = jxl::reconstruct_jpeg(bytes(&out), &|| false).unwrap();
    assert_eq!(rebuilt.as_deref(), Some(src.as_slice()), "Keep mode reconstructs the original file bit for bit");

    let back = run("photo.jxl", bytes(&out), &config(LOSSLESS, KEEP, FormatChoice::Jpeg));
    assert_eq!(back.extension, "jpg");
    assert!(back.transformed);
    assert!(pixels_equal(decode_out(&back).first(), &decode::decode_jpeg_pixels(&src, 256, 192).unwrap()));
}

#[test]
fn bmp_becomes_png_exactly() {
    let img = graphic(120, 90);
    let src = container::bmp::encode(&img);
    let out = run("old.bmp", &src, &config(BALANCED, STRIP, FormatChoice::Auto));
    assert_eq!(out.extension, "png");
    assert!(pixels_equal(decode_out(&out).first(), &img));
    let kept = run_with("old.bmp", &src, &config(LOSSLESS, STRIP, FormatChoice::Keep), &Sink::new());
    assert!(matches!(kept, Err(CodecError::AlreadyOptimal(_))), "BMP has nothing to recompress: {kept:?}");
}

#[test]
fn tiff_recompresses_losslessly() {
    let img = photo(128, 96, 17);
    let rgb: Vec<u8> = img.as_raw().chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
    let src = container::tiff::tests::rgb_tiff(128, 96, false, &rgb, Vec::new());
    let out = run("scan.tif", &src, &config(LOSSLESS, STRIP, FormatChoice::Auto));
    assert_eq!(out.extension, "tif");
    assert!(bytes(&out).len() < src.len());
    assert!(pixels_equal(decode_out(&out).first(), &img));
    let png = run("scan.tiff", &src, &config(LOSSLESS, STRIP, FormatChoice::Png));
    assert_eq!(png.extension, "png");
    assert!(pixels_equal(decode_out(&png).first(), &img));
}

#[test]
fn tiff_pages_without_a_display_mapping_are_still_recoded() {
    use container::tiff::{Entry, TAG_BITS_PER_SAMPLE, TAG_SAMPLE_FORMAT, TAG_SAMPLES_PER_PIXEL};
    // Signed 16-bit gray (elevation data, say): re-coded as stored, never shown or converted.
    let (w, h) = (64u32, 48u32);
    let samples: Vec<u8> =
        (0..w * h).flat_map(|i| (((i % w) as i16 - 32) * 100 + (i / w) as i16).to_le_bytes()).collect();
    let mut src = container::tiff::tests::rgb_tiff(w, h, false, &samples, Vec::new());
    let mut t = container::tiff::Tiff::parse(&src).unwrap();
    let ifd = &mut t.pages[0].ifd;
    ifd.set(Entry::short(TAG_BITS_PER_SAMPLE, &[16], false));
    ifd.set(Entry::short(TAG_SAMPLES_PER_PIXEL, &[1], false));
    ifd.set(Entry::short(container::tiff::TAG_PHOTOMETRIC, &[1], false));
    ifd.set(Entry::short(TAG_SAMPLE_FORMAT, &[2], false));
    src = t.write().unwrap();
    let sink = Sink::new();
    let out = run_with("dem.tif", &src, &config(LOSSLESS, STRIP, FormatChoice::Auto), &sink).unwrap();
    assert!(bytes(&out).len() < src.len() / 2, "{} vs {}", bytes(&out).len(), src.len());
    assert_eq!((out.width, out.height), (None, None));
    let mut dec = decode::tiff_decoder(bytes(&out)).unwrap();
    assert_eq!(decode::tiff_samples(dec.read_image().unwrap()), samples);
    // Converting needs the pixels, which have no agreed display mapping.
    let png = run_with("dem.tif", &src, &config(LOSSLESS, STRIP, FormatChoice::Png), &sink);
    assert!(matches!(png, Err(CodecError::Unsupported(_))), "{png:?}");
}

/// A GIF of a ball moving over flat artwork.
fn gif_animation(frames: u32) -> Vec<u8> {
    let frames = (0..frames)
        .map(|i| {
            let mut img = graphic(160, 120);
            for y in 0..120u32 {
                for x in 0..160u32 {
                    let (dx, dy) = (x as i32 - (20 + 15 * i) as i32, y as i32 - 60);
                    if dx * dx + dy * dy < 144 {
                        img.put_pixel(x, y, image::Rgba([20, 160, 60, 255]));
                    }
                }
            }
            crate::raster::Frame { rgba: img, delay_ms: 80 }
        })
        .collect();
    let pic = Picture { frames, loop_count: 0, rgba16: None, meta: Metadata::new() };
    gif::encode_lossless(&pic, false, &|| false).unwrap()
}

#[test]
fn explicit_gif_quantizes_photos_and_preserves_the_alpha_mask() {
    let img = photo(80, 60, 15);
    let jpeg = jpeg_file(&img, 92.0, None);
    let cfg = config(BALANCED, STRIP, FormatChoice::Gif);
    let out = run("photo.jpg", &jpeg, &cfg);
    assert_eq!(out.extension, "gif");
    assert!(out.transformed);
    let back = decode_out(&out);
    assert!(!back.has_alpha());
    assert_eq!(back.first().dimensions(), (80, 60));
    assert!(crate::raster::count_colors(back.first(), 256).is_some());
    let exact = config(LOSSLESS, STRIP, FormatChoice::Gif);
    let err = run_with("photo.jpg", &jpeg, &exact, &Sink::new()).unwrap_err();
    assert!(err.message().contains("256 colors"), "{err:?}");

    let mut alpha = img;
    for (i, pixel) in alpha.pixels_mut().enumerate() {
        pixel[3] = [0, 127, 128, 255][i % 4];
    }
    let png = png_file(&alpha, None);
    let out = run("alpha.png", &png, &cfg);
    let back = decode_out(&out);
    assert!(back.first().pixels().zip(alpha.pixels()).all(|(a, b)| (a[3] != 0) == (b[3] >= 128)));
    assert!(out.notes.iter().any(|n| n.contains("50%")));
    let err = run_with("alpha.png", &png, &exact, &Sink::new()).unwrap_err();
    assert!(err.message().contains("partial transparency"), "{err:?}");
    let overwrite = cfg.with("output", ParamValue::Enum(1));
    let err = run_with("alpha.png", &png, &overwrite, &Sink::new()).unwrap_err();
    assert!(err.message().contains("Beside"), "{err:?}");
}

fn apng(frames: &[RgbaImage], delays: &[u16], loops: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    let (w, h) = frames[0].dimensions();
    let mut enc = ::png::Encoder::new(&mut bytes, w, h);
    enc.set_color(::png::ColorType::Rgba);
    enc.set_depth(::png::BitDepth::Eight);
    enc.set_animated(frames.len() as u32, loops).unwrap();
    let mut writer = enc.write_header().unwrap();
    for (frame, delay) in frames.iter().zip(delays) {
        writer.set_frame_delay(*delay, 1000).unwrap();
        writer.write_image_data(frame.as_raw()).unwrap();
    }
    writer.finish().unwrap();
    bytes
}

#[test]
fn explicit_gif_from_apng_preserves_timing_canvas_and_loops() {
    let frames: Vec<_> =
        (0..3)
            .map(|i| {
                RgbaImage::from_fn(12, 8, |x, _| {
                    if x / 4 == i { image::Rgba([0, 255, 120, 255]) } else { image::Rgba([0; 4]) }
                })
            })
            .collect();
    let exact = config(LOSSLESS, STRIP, FormatChoice::Gif);
    for loops in [0, 1, 2, 6] {
        let src = apng(&frames, &[20, 70, 120], loops);
        let out = run("art.apng", &src, &exact);
        let back = decode_out(&out);
        assert_eq!(back.loop_count, loops);
        assert_eq!(back.frames.len(), 3);
        assert!(back.frames.iter().zip(&frames).all(|(a, b)| a.rgba == *b));
        assert_eq!(back.frames.iter().map(|f| f.delay_ms).collect::<Vec<_>>(), [20, 70, 120]);
    }
    let src = apng(&frames, &[33, 33, 34], 0);
    let err = run_with("art.apng", &src, &exact, &Sink::new()).unwrap_err();
    assert!(err.message().contains("10 ms"), "{err:?}");
    let out = run("art.apng", &src, &config(BALANCED, STRIP, FormatChoice::Gif));
    assert_eq!(out.duration_ms, Some(100));
    let back = decode_out(&out);
    assert_eq!(back.frames.iter().map(|f| f.delay_ms).collect::<Vec<_>>(), [30, 40, 30]);
    assert!(out.notes.iter().any(|n| n.contains("10 ms")));
}

#[test]
fn explicit_gif_from_animated_webp_keeps_full_frames() {
    let frames = (0..3)
        .map(|i| crate::raster::Frame {
            rgba: RgbaImage::from_fn(32, 24, |x, _| image::Rgba([(x * 8) as u8, i * 50, 0, 255])),
            delay_ms: 80,
        })
        .collect();
    let pic = Picture { frames, loop_count: 3, rgba16: None, meta: Metadata::new() };
    let settings = webp::Settings { lossless: true, quality: 100.0, level: 4, method: 4, exact: true, threads: 1 };
    let src = webp::encode_animation(&pic, &settings, true, &|| false).unwrap();
    let out = run("clip.webp", &src, &config(LOSSLESS, STRIP, FormatChoice::Gif));
    let back = decode_out(&out);
    assert_eq!(back.loop_count, 3);
    assert_eq!(back.frames.len(), pic.frames.len());
    assert_eq!(out.duration_ms, Some(240));
    assert!(back.frames.iter().zip(&pic.frames).all(|(a, b)| a.rgba == b.rgba && a.delay_ms == b.delay_ms));
}

#[test]
fn gif_animation_round_trips() {
    let src = gif_animation(8);
    let (reference, _) = decode::decode(ImageFormat::Gif, &src, DecodeOptions::FULL).unwrap();
    // The lossless GIF pass either finds a smaller exact encoding or says there is none.
    match run_with("anim.gif", &src, &config(LOSSLESS, STRIP, FormatChoice::Auto), &Sink::new()) {
        Ok(out) => {
            assert!(bytes(&out).len() < src.len());
            let decoded = decode_out(&out);
            assert_eq!(decoded.frames.len(), reference.frames.len());
            for (a, b) in decoded.frames.iter().zip(&reference.frames) {
                assert!(pixels_equal(&a.rgba, &b.rgba));
                assert_eq!(a.delay_ms, b.delay_ms);
            }
        }
        Err(e) => assert!(matches!(e, CodecError::AlreadyOptimal(_)), "{e:?}"),
    }

    let webp = run("anim.gif", &src, &config(LOSSLESS, STRIP, FormatChoice::WebP));
    assert_eq!(webp.extension, "webp");
    let decoded = decode_out(&webp);
    assert_eq!(decoded.frames.len(), reference.frames.len());
    assert!(decoded.frames.iter().zip(&reference.frames).all(|(a, b)| pixels_equal(&a.rgba, &b.rgba)));

    for format in [FormatChoice::Jpeg, FormatChoice::Avif] {
        let err = run_with("anim.gif", &src, &config(BALANCED, STRIP, format), &Sink::new()).unwrap_err();
        assert!(err.message().contains("still-image"), "{err:?}");
    }
}

#[test]
fn webp_avif_jxl_sources() {
    let img = photo(160, 120, 19);
    let webp_src = webp::encode_still(
        &img,
        &webp::Settings { lossless: true, quality: 100.0, level: 1, method: 0, exact: true, threads: 1 },
        &|| false,
    )
    .unwrap();
    let webp_src =
        container::riff::with_metadata(&webp_src, None, Some(&crate::meta::tests::sample_exif(1)), Some(XMP), false)
            .unwrap();
    let out = run("p.webp", &webp_src, &config(BALANCED, STRIP, FormatChoice::Auto));
    assert_eq!(out.extension, "webp");
    assert!(bytes(&out).len() < webp_src.len() / 2);
    assert!(quality::ssimulacra2(&img, decode_out(&out).first()) >= 82.0);
    let stripped = container::riff::chunks(bytes(&out)).unwrap();
    assert!(container::riff::metadata(&stripped).1.is_none(), "EXIF removed");

    let avif_settings = avif::Settings { quality: 95.0, speed: 9, threads: 2 };
    let avif_src =
        avif::encode(&img, avif_settings, Some(&display_icc()), Some(&crate::meta::tests::sample_exif(1)), Some(XMP))
            .unwrap();
    let out = run("p.avif", &avif_src, &config(LOSSLESS, STRIP, FormatChoice::Auto));
    assert_eq!(out.extension, "avif");
    let heif = container::heif::Heif::parse(bytes(&out)).unwrap();
    assert_eq!(heif.metadata(), (None, None));
    assert_eq!(heif.icc(), Some(display_icc().as_slice()));
    let original = avif::decode(&avif_src, 1).unwrap();
    assert!(pixels_equal(decode_out(&out).first(), original.first()));

    let pic = Picture::still(img.clone(), Metadata::new());
    let jxl_settings = jxl::Settings { quality: None, effort: 1, keep_invisible: true, threads: 1 };
    let jxl_src = jxl::encode(&pic, None, jxl_settings, &|| false).unwrap();
    let out = run("p.jxl", &jxl_src, &config(LOSSLESS, STRIP, FormatChoice::Auto));
    assert_eq!(out.extension, "jxl");
    assert!(bytes(&out).len() < jxl_src.len());
    assert!(pixels_equal(decode_out(&out).first(), &img));
}

#[test]
fn optimal_input_is_reported_without_a_copy() {
    let src = png_file(&graphic(128, 96), None);
    let cfg = config(LOSSLESS, STRIP, FormatChoice::Auto);
    let once = run("a.png", &src, &cfg);
    let twice = run_with("a.png", bytes(&once), &cfg, &Sink::new()).unwrap_err();
    assert!(matches!(twice, CodecError::AlreadyOptimal(_)), "{twice:?}");

    // The target-size solver takes the unchanged file as its full-quality candidate.
    let over = cfg.clone().with("max_size", ParamValue::ByteSize(Some(bytes(&once).len() as u64 / 2)));
    let candidate = run("a.png", bytes(&once), &over);
    assert_eq!(bytes(&candidate), bytes(&once));
    assert_eq!((candidate.width, candidate.height, candidate.ssimulacra2), (Some(128), Some(96), Some(100.0)));
    let solving = cfg.with(reserved::QUALITY, ParamValue::Number(100.0));
    let candidate = run_with("a.png", bytes(&once), &solving, &Sink::new());
    assert!(!matches!(candidate, Err(CodecError::AlreadyOptimal(_))), "{candidate:?}");
}

#[test]
fn damaged_inputs_are_corrupt() {
    let img = photo(64, 64, 23);
    let files = [
        ("x.png", png_file(&img, None)),
        ("x.jpg", jpeg_file(&img, 90.0, None)),
        ("x.gif", container::gif::tests::sample_animation(3, false)),
        ("x.bmp", container::bmp::encode(&img)),
        (
            "x.webp",
            webp::encode_still(
                &img,
                &webp::Settings { lossless: false, quality: 80.0, level: 6, method: 4, exact: false, threads: 1 },
                &|| false,
            )
            .unwrap(),
        ),
        (
            "x.avif",
            avif::encode(&img, avif::Settings { quality: 80.0, speed: 10, threads: 1 }, None, None, None).unwrap(),
        ),
    ];
    for (name, data) in &files {
        for cut in [data.len() / 2, 40, 12] {
            let sink = Sink::new();
            match run_with(name, &data[..cut], &config(BALANCED, STRIP, FormatChoice::Auto), &sink) {
                Err(CodecError::Corrupt(_)) => {}
                other => panic!("{name} cut at {cut}: {other:?}"),
            }
        }
    }
    let sink = Sink::new();
    let garbage = [&b"\x89PNG\r\n\x1a\n"[..], &[0xAB; 200]].concat();
    assert!(matches!(
        run_with("g.png", &garbage, &config(BALANCED, STRIP, FormatChoice::Auto), &sink),
        Err(CodecError::Corrupt(_))
    ));
    let not_png = b"definitely not an image".to_vec();
    assert!(matches!(
        run_with("g.png", &not_png, &config(BALANCED, STRIP, FormatChoice::Auto), &sink),
        Err(CodecError::Corrupt(_))
    ));
}

#[test]
fn cancellation_stops_jobs() {
    let img = photo(256, 256, 29);
    for (name, data) in [("c.png", png_file(&img, None)), ("c.jpg", jpeg_file(&img, 95.0, None))] {
        for at in [1, 10, 40] {
            let sink = Sink::cancelling_at(at);
            let result = run_with(name, &data, &config(AGGRESSIVE, STRIP, FormatChoice::WebP), &sink);
            assert!(matches!(result, Err(CodecError::Cancelled)), "{name} at {at}: {result:?}");
        }
    }
}

#[test]
fn oversized_images_are_refused_before_decoding() {
    let wide = png_file(&RgbaImage::new(30_001, 1), None);
    let sink = Sink::new();
    match run_with("wide.png", &wide, &config(LOSSLESS, STRIP, FormatChoice::Auto), &sink) {
        Err(CodecError::LimitExceeded(m)) => assert!(m.contains("30000") || m.contains("30 000"), "{m}"),
        other => panic!("{other:?}"),
    }
    // A JPEG header claiming 60000×60000 is rejected from its frame header alone.
    let mut huge = container::jpeg::tests::header(&[]);
    huge[5 + 2..9 + 2].copy_from_slice(&[0xEA, 0x60, 0xEA, 0x60]);
    huge.extend_from_slice(&[0, 0, 0xFF, 0xD9]);
    assert!(matches!(
        run_with("huge.jpg", &huge, &config(BALANCED, STRIP, FormatChoice::Auto), &sink),
        Err(CodecError::LimitExceeded(_))
    ));
}

#[test]
fn solver_quality_and_scale_are_honoured() {
    let img = photo(240, 180, 31);
    let src = jpeg_file(&img, 95.0, None);
    let at = |q: f64| {
        let cfg = config(BALANCED, STRIP, FormatChoice::Auto).with(reserved::QUALITY, ParamValue::Number(q));
        run("q.jpg", &src, &cfg)
    };
    let (low, high) = (at(10.0), at(90.0));
    assert!(bytes(&low).len() < bytes(&high).len());
    assert!(low.ssimulacra2.unwrap() < high.ssimulacra2.unwrap());

    let cfg = config(BALANCED, STRIP, FormatChoice::Auto).with(reserved::SCALE, ParamValue::Number(0.5));
    let half = run("q.jpg", &src, &cfg);
    assert_eq!((half.width, half.height), (Some(120), Some(90)));
    assert_eq!(decode_out(&half).first().dimensions(), (120, 90));
}

/// Pictures with no lossy encode in their format (a TIFF, a PNG that fits a palette) still
/// answer the solver: its quality leaves them lossless, and its scale shrinks them.
#[test]
fn solver_scale_reaches_formats_without_a_lossy_mode() {
    let img = photo(240, 180, 37);
    let rgb: Vec<u8> = img.as_raw().chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
    let tiff = container::tiff::tests::rgb_tiff(240, 180, false, &rgb, Vec::new());
    let gray = RgbaImage::from_fn(240, 180, |x, y| {
        let v = img.get_pixel(x, y)[1];
        image::Rgba([v, v, v, 255])
    });
    let gray_png = png_file(&gray, None);
    for (name, src) in [("scan.tif", &tiff), ("gray.png", &gray_png)] {
        let solver = |scale: Option<f64>| {
            let cfg = config(BALANCED, STRIP, FormatChoice::Auto).with(reserved::QUALITY, ParamValue::Number(40.0));
            let cfg = match scale {
                Some(s) => cfg.with(reserved::SCALE, ParamValue::Number(s)),
                None => cfg,
            };
            run(name, src, &cfg)
        };
        let full = solver(None);
        assert!(bytes(&full).len() < src.len(), "{name}: the quality pass recompresses");
        assert_eq!(decode_out(&full).first().dimensions(), (240, 180), "{name}");
        let half = solver(Some(0.5));
        assert_eq!((half.width, half.height), (Some(120), Some(90)), "{name}");
        assert_eq!(decode_out(&half).first().dimensions(), (120, 90), "{name}");
        assert!(bytes(&half).len() < bytes(&full).len(), "{name}: the scale pass is smaller");
    }
}

#[test]
fn previews_follow_the_requested_size() {
    let img = photo(300, 200, 41);
    let (png, jpeg) = (png_file(&img, None), jpeg_file(&img, 90.0, Some(6)));
    // Every way a preview is made: decoded pixels (PNG; JPEG re-encoded lossily), coefficients
    // read by the lossless transcode, and coefficients read only for the preview (JPEG → JPEG XL).
    for (name, data, intensity, format) in [
        ("p.png", &png, LOSSLESS, FormatChoice::Auto),
        ("p.jpg", &jpeg, BALANCED, FormatChoice::Auto),
        ("p.jpg", &jpeg, LOSSLESS, FormatChoice::Auto),
        ("p.jpg", &jpeg, LOSSLESS, FormatChoice::Jxl),
    ] {
        let previews = |edge: Option<f64>| {
            // A key that is not a number reads as "no preview size", like an unset one.
            let size = edge.map_or(ParamValue::Bool(false), ParamValue::Number);
            let cfg = config(intensity, STRIP, format).with(reserved::PREVIEW_PX, size);
            let sink = Sink::new();
            run_with(name, data, &cfg, &sink).unwrap();
            sink.previews.lock().unwrap().clone()
        };
        assert!(previews(None).is_empty(), "{name}: preview sent without a viewer");
        let rotated = name.ends_with(".jpg");
        for (edge, want) in [(64.0, 64), (160.0, 160), (2048.0, 300)] {
            let got = previews(Some(edge));
            assert_eq!(got.len(), 1, "{name} at {edge}");
            let (w, h, _) = got[0];
            assert_eq!(w.max(h), want, "{name} at {edge}: {w}x{h}");
            assert_eq!(h > w, rotated, "{name}: preview is not in display orientation");
        }
    }
}

#[test]
fn thread_budget_holds_and_does_not_change_results() {
    let img = graphic(300, 200);
    let photo_img = photo(320, 240, 43);
    for (name, data, intensity) in
        [("t.png", png_file(&img, None), LOSSLESS), ("t.jpg", jpeg_file(&photo_img, 95.0, None), BALANCED)]
    {
        let at = |threads: f64| {
            let cfg = config(intensity, STRIP, FormatChoice::Auto).with(reserved::THREADS, ParamValue::Number(threads));
            let sink = Sink::new();
            let out = run_with(name, &data, &cfg, &sink).unwrap();
            let names = sink.threads.lock().unwrap().clone();
            (bytes(&out).to_vec(), names)
        };
        let (one, names) = at(1.0);
        assert!(names.iter().all(|n| n == "lighter-image-0"), "{name}: {names:?}");
        let (four, _) = at(4.0);
        assert!(one == four, "{name}: output depends on the thread count");
    }
}

/// Savings and timings over the synthetic corpus plus any files listed in `LIGHTER_IMAGE_CORPUS`:
/// `cargo test ... corpus_report -- --ignored --nocapture`.
#[test]
#[ignore = "measurement, not a check"]
fn corpus_report() {
    let photo_img = photo(1600, 1200, 41);
    let art = graphic(1200, 900);
    let rgb: Vec<u8> = photo_img.as_raw().chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
    let corpus: Vec<(&str, Vec<u8>)> = vec![
        ("photo.png", png_file(&photo_img, None)),
        ("art.png", png_file(&art, None)),
        ("photo.jpg", jpeg_file(&photo_img, 92.0, Some(1))),
        (
            "photo.webp",
            webp::encode_still(
                &photo_img,
                &webp::Settings { lossless: false, quality: 92.0, level: 6, method: 4, exact: false, threads: 1 },
                &|| false,
            )
            .unwrap(),
        ),
        (
            "photo.avif",
            avif::encode(&photo_img, avif::Settings { quality: 92.0, speed: 9, threads: 4 }, None, None, None).unwrap(),
        ),
        (
            "photo.jxl",
            jxl::encode(
                &Picture::still(photo_img.clone(), Metadata::new()),
                None,
                jxl::Settings { quality: Some(95.0), effort: 3, keep_invisible: false, threads: 4 },
                &|| false,
            )
            .unwrap(),
        ),
        ("anim.gif", container::gif::tests::sample_animation(24, true)),
        ("scan.tif", container::tiff::tests::rgb_tiff(1600, 1200, false, &rgb, Vec::new())),
        ("old.bmp", container::bmp::encode(&art)),
    ];
    // Real files to add, separated by ';' (paths are read, never written).
    let extra: Vec<(String, Vec<u8>)> = std::env::var("LIGHTER_IMAGE_CORPUS")
        .map(|list| {
            list.split(';')
                .filter(|p| !p.is_empty())
                .map(|p| {
                    let name = std::path::Path::new(p).file_name().map_or(p.into(), |n| n.to_string_lossy().into());
                    (name, std::fs::read(p).unwrap_or_else(|e| panic!("{p}: {e}")))
                })
                .collect()
        })
        .unwrap_or_default();
    let corpus: Vec<(&str, Vec<u8>)> =
        corpus.into_iter().chain(extra.iter().map(|(n, d)| (n.as_str(), d.clone()))).collect();
    println!(
        "{:<26} {:>10} {:<10} {:>12} {:>7} {:>6} {:>8}",
        "file", "input", "mode", "output", "saved", "ssim2", "ms"
    );
    for (name, data) in &corpus {
        for (label, intensity, format) in [
            ("lossless", LOSSLESS, FormatChoice::Auto),
            ("balanced", BALANCED, FormatChoice::Auto),
            ("aggressive", AGGRESSIVE, FormatChoice::Auto),
            ("->webp", BALANCED, FormatChoice::WebP),
            ("->avif", BALANCED, FormatChoice::Avif),
            ("->jxl", BALANCED, FormatChoice::Jxl),
        ] {
            let start = std::time::Instant::now();
            let out = run(name, data, &config(intensity, STRIP, format));
            let ms = start.elapsed().as_millis();
            let n = bytes(&out).len();
            println!(
                "{:<26} {:>10} {:<10} {:>12} {:>6.1}% {:>6.1} {:>8}  {}",
                name,
                data.len(),
                label,
                format!("{n} {}", out.extension),
                100.0 * (1.0 - n as f64 / data.len() as f64),
                out.ssimulacra2.unwrap_or(f32::NAN),
                ms,
                out.notes.join(" ")
            );
        }
    }
}

/// A JPEG with an MPF index and one secondary image (as phones store HDR gain maps).
fn mpf_jpeg(orientation: u16) -> (Vec<u8>, Vec<u8>) {
    let mut index = b"MPF\0II*\0".to_vec();
    index.extend_from_slice(&8u32.to_le_bytes());
    index.extend_from_slice(&1u16.to_le_bytes());
    index.extend_from_slice(&0xB002u16.to_le_bytes());
    index.extend_from_slice(&7u16.to_le_bytes());
    index.extend_from_slice(&32u32.to_le_bytes());
    index.extend_from_slice(&26u32.to_le_bytes());
    index.extend_from_slice(&0u32.to_le_bytes());
    index.extend_from_slice(&[0; 32]);
    let markers =
        vec![(0xE1, container::jpeg::exif_segment(&crate::meta::tests::sample_exif(orientation))), (0xE2, index)];
    let mut primary = jpeg::encode_plain(&photo(192, 128, 43), 92.0, &markers);
    let secondary = jpeg::encode_plain(&photo(48, 32, 47), 80.0, &Vec::new());
    let base = primary.windows(4).position(|w| w == b"MPF\0").unwrap() + 4;
    let entries = base + 26;
    let primary_len = primary.len() as u32;
    primary[entries + 4..entries + 8].copy_from_slice(&primary_len.to_le_bytes());
    primary[entries + 20..entries + 24].copy_from_slice(&(secondary.len() as u32).to_le_bytes());
    primary[entries + 24..entries + 28].copy_from_slice(&(primary_len - base as u32).to_le_bytes());
    let mut file = primary;
    file.extend_from_slice(&secondary);
    (file, secondary)
}

fn secondary_images(jpeg: &[u8]) -> Vec<Vec<u8>> {
    let info = container::jpeg::parse(jpeg).unwrap();
    match container::jpeg::Mpf::find(jpeg, &info).unwrap() {
        Some(m) => {
            // The re-pointed index must locate the same bytes.
            let again = m
                .attach(
                    jpeg[..container::jpeg::primary_end(jpeg, container::jpeg::first_scan_offset(jpeg).unwrap())
                        .unwrap()]
                        .to_vec(),
                )
                .unwrap();
            assert_eq!(again, jpeg);
            let reparsed = container::jpeg::parse(jpeg).unwrap();
            let found = container::jpeg::Mpf::find(jpeg, &reparsed).unwrap().unwrap();
            found.images().iter().map(|i| i.to_vec()).collect()
        }
        None => Vec::new(),
    }
}

#[test]
fn secondary_images_survive_jpeg_optimisation() {
    let (src, secondary) = mpf_jpeg(1);
    assert_eq!(secondary_images(&src), vec![secondary.clone()]);
    for intensity in [LOSSLESS, BALANCED] {
        for metadata in [STRIP, KEEP] {
            let out = run("hdr.jpg", &src, &config(intensity, metadata, FormatChoice::Auto));
            assert_eq!(out.extension, "jpg");
            assert!(bytes(&out).len() < src.len());
            assert_eq!(
                secondary_images(bytes(&out)),
                vec![secondary.clone()],
                "intensity {intensity} metadata {metadata}"
            );
        }
    }
    // Rotating the primary would misalign a gain map: the lossy path drops it and says so, but
    // the lossless path keeps it.
    let (rotated, secondary) = mpf_jpeg(6);
    let out = run("hdr.jpg", &rotated, &config(LOSSLESS, STRIP, FormatChoice::Auto));
    assert_eq!(secondary_images(bytes(&out)), vec![secondary]);
}

#[test]
fn content_credentials_follow_the_metadata_mode() {
    let img = photo(64, 48, 9);
    let mut manifest = b"JP\0\x01\0\0\0\x01".to_vec();
    manifest.extend_from_slice(&container::heif::make_box(b"jumb", &container::heif::make_box(b"jumd", b"c2pa")));
    let src = jpeg::encode_plain(&img, 90.0, &vec![(0xEB, manifest)]);
    let keep = run_with("signed.jpg", &src, &config(BALANCED, KEEP, FormatChoice::Auto), &Sink::new());
    assert!(matches!(keep, Err(CodecError::Unsupported(_))), "{keep:?}");

    let out = run("signed.jpg", &src, &config(LOSSLESS, STRIP, FormatChoice::Auto));
    let info = container::jpeg::parse(bytes(&out)).unwrap();
    assert!(!info.segments.iter().any(|s| s.marker == 0xEB), "manifest removed");
    assert!(out.notes.iter().any(|n| n == container::CREDENTIALS_REMOVED), "{:?}", out.notes);
}

#[test]
fn explicit_avif_keeps_small_icons() {
    let src = png_file(&graphic(24, 16), None);
    let out = run("icon.png", &src, &config(BALANCED, STRIP, FormatChoice::Avif));
    assert_eq!(out.extension, "avif");
    assert!(out.transformed);
    assert_eq!(decode_out(&out).first().dimensions(), (24, 16));
}

/// The config of an embedded request bounded to `max` (display pixels).
fn embedded(intensity: u16, max: (u32, u32), keep_orientation: bool) -> ResolvedConfig {
    let cfg = config(intensity, STRIP, FormatChoice::Keep)
        .with(reserved::MAX_WIDTH, ParamValue::Number(f64::from(max.0)))
        .with(reserved::MAX_HEIGHT, ParamValue::Number(f64::from(max.1)));
    if keep_orientation { cfg.with(reserved::KEEP_ORIENTATION, ParamValue::Bool(true)) } else { cfg }
}

#[test]
fn embedded_pictures_fit_inside_their_bound() {
    // Stored 300×200, displayed 200×300 (EXIF orientation 6).
    let img = photo(300, 200, 51);
    let jpeg = jpeg_file(&img, 95.0, Some(6));
    for intensity in [LOSSLESS, BALANCED] {
        // Upright pixels: the displayed size is what fits, and nothing is left to rotate.
        let out = run("p.jpg", &jpeg, &embedded(intensity, (100, 100), false));
        assert_eq!((out.width, out.height), (Some(67), Some(100)), "intensity {intensity}");
        let info = container::jpeg::parse(bytes(&out)).unwrap();
        assert_eq!((info.width, info.height, info.metadata().orientation), (67, 100, 1));

        // Kept orientation: the stored pixels shrink in place and the tag stays.
        let out = run("p.jpg", &jpeg, &embedded(intensity, (100, 100), true));
        assert_eq!((out.width, out.height), (Some(67), Some(100)), "intensity {intensity}");
        let info = container::jpeg::parse(bytes(&out)).unwrap();
        assert_eq!((info.width, info.height, info.metadata().orientation), (100, 67, 6));
        assert!(out.ssimulacra2.is_some_and(|s| s > 0.0));
    }

    // Lossless formats stay lossless; an orientation tag survives as PNG eXIf.
    let png = png_file(&graphic(300, 200), Some(8));
    let out = run("g.png", &png, &embedded(LOSSLESS, (150, 1000), true));
    assert_eq!((out.extension.as_str(), out.width, out.height), ("png", Some(150), Some(225)));
    let decoded = decode::decode_png(bytes(&out), DecodeOptions::FULL).unwrap();
    assert_eq!(decoded.picture.first().dimensions(), (225, 150));
    assert_eq!(decoded.picture.meta.orientation, 8);

    // Never upscaled: a picture inside its bound gets the usual lossless pass.
    let small = run("p.jpg", &jpeg, &embedded(LOSSLESS, (4000, 4000), true));
    let info = container::jpeg::parse(bytes(&small)).unwrap();
    assert_eq!((info.width, info.height, info.metadata().orientation), (300, 200, 6));
    assert_eq!((small.width, small.height, small.ssimulacra2), (Some(200), Some(300), Some(100.0)));
}

#[test]
fn fitting_never_rounds_past_the_bound() {
    for (w, h) in [(4032, 3024), (3001, 1999), (1, 9999), (7, 3), (1023, 1025), (65_000, 2)] {
        for bound in [(1, 1), (100, 100), (333, 77), (640, 480), (1920, 1080), (5000, 5000)] {
            match fit_scale((w, h), bound) {
                Some(s) => {
                    let (fw, fh) = resize::scaled_size(w, h, s);
                    assert!(fw <= bound.0 && fh <= bound.1, "{w}×{h} in {bound:?}: {fw}×{fh}");
                    assert!(fw == bound.0 || fh == bound.1 || fw == 1 || fh == 1, "{w}×{h} in {bound:?}: {fw}×{fh}");
                }
                None => assert!(w <= bound.0 && h <= bound.1),
            }
        }
    }
}

#[test]
fn fitted_pictures_settle_for_the_closest_quality() {
    // Fine colour noise: once its chroma is subsampled again no JPEG quality reaches the
    // perceptual target, yet a picture asked to fit a bound must still come back fitted.
    let mut seed = 7u32;
    let noise = RgbaImage::from_fn(480, 320, |_, _| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let [r, g, b, _] = seed.to_le_bytes();
        image::Rgba([r, g, b, 255])
    });
    let jpeg = jpeg_file(&noise, 95.0, None);
    let out = run("noise.jpg", &jpeg, &embedded(BALANCED, (240, 240), true));
    assert_eq!((out.extension.as_str(), out.width, out.height), ("jpg", Some(240), Some(160)));
    let score = out.ssimulacra2.unwrap();
    assert!(score < SSIMULACRA2_PERCEPTUAL, "the fallback was exercised: {score}");
    assert!(bytes(&out).len() < jpeg.len());
}

#[test]
fn fitted_exact_pixels_never_settle_below_the_target() {
    // Colour noise from a lossless source: no palette (the PNG lossy mode) gets near the
    // perceptual target, so the fitted picture is stored exactly instead.
    let mut seed = 11u32;
    let noise = RgbaImage::from_fn(480, 320, |_, _| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let [r, g, b, _] = seed.to_le_bytes();
        image::Rgba([r, g, b, 255])
    });
    let png = png_file(&noise, None);
    for intensity in [BALANCED, AGGRESSIVE] {
        let out = run("noise.png", &png, &embedded(intensity, (240, 240), false));
        assert_eq!((out.extension.as_str(), out.width, out.height), ("png", Some(240), Some(160)));
        // What the same picture would need standalone: the target, or the floor as a fallback.
        let floor = if intensity == BALANCED { SSIMULACRA2_PERCEPTUAL } else { SSIMULACRA2_FLOOR };
        let score = out.ssimulacra2.unwrap();
        assert!(score >= floor, "intensity {intensity}: settled for {score}");
        assert!(bytes(&out).len() < png.len());
    }
}

#[test]
fn fitted_tiffs_keep_their_orientation_tag_when_asked() {
    use container::tiff::{Entry, TAG_HEIGHT, TAG_ORIENTATION, TAG_WIDTH, Tiff};
    // Stored 300×200, displayed 200×300 (orientation 6).
    let img = photo(300, 200, 23);
    let rgb: Vec<u8> = img.as_raw().chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
    let src = container::tiff::tests::rgb_tiff(300, 200, false, &rgb, vec![Entry::short(TAG_ORIENTATION, &[6], false)]);
    let stored = |out: &OutputMeta| {
        let t = Tiff::parse(bytes(out)).unwrap();
        let ifd = &t.pages[0].ifd;
        (ifd.uint(TAG_WIDTH, false), ifd.uint(TAG_HEIGHT, false), ifd.uint(TAG_ORIENTATION, false))
    };

    let kept = run("scan.tif", &src, &embedded(LOSSLESS, (100, 100), true));
    assert_eq!((kept.extension.as_str(), kept.width, kept.height), ("tif", Some(67), Some(100)));
    assert_eq!(stored(&kept), (Some(100), Some(67), Some(6)), "stored order and tag kept");
    let shown = decode_out(&kept);
    assert_eq!((shown.first().dimensions(), shown.meta.orientation), ((100, 67), 6));

    let upright = run("scan.tif", &src, &embedded(LOSSLESS, (100, 100), false));
    assert_eq!((upright.width, upright.height), (Some(67), Some(100)));
    assert_eq!(stored(&upright), (Some(67), Some(100), None), "turned upright, no tag");
}

#[test]
fn tiffs_that_cannot_be_shown_are_not_fitted() {
    use container::tiff::{Entry, TAG_BITS_PER_SAMPLE, TAG_SAMPLE_FORMAT, TAG_SAMPLES_PER_PIXEL};
    // Signed 16-bit gray: re-coded as stored when it fits, refused when it would need resampling.
    let (w, h) = (64u32, 48u32);
    let samples: Vec<u8> = (0..w * h).flat_map(|i| ((i % w) as i16 * 50 - (i / w) as i16).to_le_bytes()).collect();
    let mut t =
        container::tiff::Tiff::parse(&container::tiff::tests::rgb_tiff(w, h, false, &samples, Vec::new())).unwrap();
    let ifd = &mut t.pages[0].ifd;
    ifd.set(Entry::short(TAG_BITS_PER_SAMPLE, &[16], false));
    ifd.set(Entry::short(TAG_SAMPLES_PER_PIXEL, &[1], false));
    ifd.set(Entry::short(container::tiff::TAG_PHOTOMETRIC, &[1], false));
    ifd.set(Entry::short(TAG_SAMPLE_FORMAT, &[2], false));
    let src = t.write().unwrap();
    let sink = Sink::new();
    let inside = run_with("dem.tif", &src, &embedded(LOSSLESS, (64, 64), false), &sink).unwrap();
    assert_eq!(inside.extension, "tif");
    let outside = run_with("dem.tif", &src, &embedded(LOSSLESS, (32, 32), false), &sink);
    assert!(matches!(outside, Err(CodecError::Unsupported(_))), "{outside:?}");
}
