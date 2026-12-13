//! Test doubles shared by the integration tests: a `HostServices` that recompresses JPEG/PNG in
//! pure Rust under the same rules as the real host (embedded items get quality settings, the
//! bound they must fit and the format they asked for, nothing else), records every embedded
//! request, and runs the real bundled qpdf from `LIGHTER_TOOLS_DIR`; a sink that records
//! previews; and generators for synthetic images and a TrueType font.

#![allow(dead_code)]

use std::cell::Cell;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Mutex, Once};

use lighter_plugin_sdk::common::{MAX_SIZE, OUTPUT, reserved};
use lighter_plugin_sdk::host::{
    EmbeddedRequest, EmbeddedResult, HostServices, HwVideoPermit, ToolInvocation, ToolOutput,
};
use lighter_plugin_sdk::{
    CodecError, InputSource, OutputData, OutputMeta, ParamValue, Preview, ProgressSink, ResolvedConfig,
};

thread_local! {
    static TOOLS: Cell<bool> = const { Cell::new(true) };
}

/// Runs `f` with qpdf hidden from the codec on this thread.
pub fn without_tools<T>(f: impl FnOnce() -> T) -> T {
    TOOLS.with(|t| t.set(false));
    let out = f();
    TOOLS.with(|t| t.set(true));
    out
}

/// The bundled qpdf, if `LIGHTER_TOOLS_DIR` points at it.
pub fn qpdf_exe() -> Option<PathBuf> {
    let dir = std::env::var_os("LIGHTER_TOOLS_DIR")?;
    let exe = PathBuf::from(dir).join("qpdf").join(if cfg!(windows) { "qpdf.exe" } else { "qpdf" });
    exe.is_file().then_some(exe)
}

pub struct TestHost;

fn decode_raster(data: &[u8]) -> Option<(u32, u32, u8, Vec<u8>)> {
    if data.starts_with(&[0xFF, 0xD8]) {
        use zune_jpeg::zune_core::bytestream::ZCursor;
        use zune_jpeg::zune_core::colorspace::ColorSpace;
        use zune_jpeg::zune_core::options::DecoderOptions;
        let mut probe = zune_jpeg::JpegDecoder::new(ZCursor::new(data));
        probe.decode_headers().ok()?;
        let components = probe.info()?.components;
        let (space, channels) = match components {
            1 => (ColorSpace::Luma, 1),
            3 => (ColorSpace::RGB, 3),
            _ => return None,
        };
        let mut decoder = zune_jpeg::JpegDecoder::new_with_options(
            ZCursor::new(data),
            DecoderOptions::default().jpeg_set_out_colorspace(space),
        );
        let pixels = decoder.decode().ok()?;
        let info = decoder.info()?;
        return Some((u32::from(info.width), u32::from(info.height), channels, pixels));
    }
    if data.starts_with(b"\x89PNG") {
        let mut reader = png::Decoder::new(std::io::Cursor::new(data)).read_info().ok()?;
        let mut buf = vec![0; reader.output_buffer_size()?];
        let frame = reader.next_frame(&mut buf).ok()?;
        let channels = match (frame.color_type, frame.bit_depth) {
            (png::ColorType::Grayscale, png::BitDepth::Eight) => 1,
            (png::ColorType::Rgb, png::BitDepth::Eight) => 3,
            _ => return None,
        };
        buf.truncate(frame.buffer_size());
        return Some((frame.width, frame.height, channels, buf));
    }
    None
}

pub fn encode_jpeg(w: u32, h: u32, ch: u8, px: &[u8], q: u8) -> Vec<u8> {
    let mut out = Vec::new();
    let kind = if ch == 1 { jpeg_encoder::ColorType::Luma } else { jpeg_encoder::ColorType::Rgb };
    jpeg_encoder::Encoder::new(&mut out, q).encode(px, w as u16, h as u16, kind).unwrap();
    out
}

pub fn encode_png(w: u32, h: u32, ch: u8, px: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut e = png::Encoder::new(&mut out, w, h);
    e.set_color(if ch == 1 { png::ColorType::Grayscale } else { png::ColorType::Rgb });
    e.set_depth(png::BitDepth::Eight);
    let mut wr = e.write_header().unwrap();
    wr.write_image_data(px).unwrap();
    wr.finish().unwrap();
    out
}

/// What one `compress_embedded` call asked for.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub name: String,
    pub target_format: Option<String>,
    pub max_dimensions: Option<(u32, u32)>,
    pub preserve_orientation_tag: bool,
    pub threads: usize,
}

static REQUESTS: Mutex<Vec<Request>> = Mutex::new(Vec::new());

/// The embedded requests made so far whose name contains `name`.
pub fn requests(name: &str) -> Vec<Request> {
    REQUESTS.lock().unwrap().iter().filter(|r| r.name.contains(name)).cloned().collect()
}

/// EXIF orientation of a JPEG (1 when it has none).
fn jpeg_orientation(data: &[u8]) -> u16 {
    let at = data.windows(6).position(|w| w == b"Exif\0\0").map(|i| i + 6);
    let Some(tiff) = at.and_then(|i| data.get(i..)) else { return 1 };
    let little = tiff.starts_with(b"II");
    let u16_at = |o: usize| {
        tiff.get(o..o + 2)
            .map(|b| if little { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) })
    };
    let ifd = tiff.get(4..8).map(|b| {
        let b = [b[0], b[1], b[2], b[3]];
        (if little { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) }) as usize
    });
    let Some((ifd, count)) = ifd.and_then(|i| Some((i, u16_at(i)?))) else { return 1 };
    (0..usize::from(count))
        .map(|n| ifd + 2 + n * 12)
        .find(|&e| u16_at(e) == Some(0x0112))
        .and_then(|e| u16_at(e + 8))
        .unwrap_or(1)
}

/// Area-average resize of interleaved 8-bit samples.
fn shrink(w: u32, h: u32, ch: u8, px: &[u8], tw: u32, th: u32) -> Vec<u8> {
    let ch = usize::from(ch);
    let mut out = Vec::with_capacity(tw as usize * th as usize * ch);
    for ty in 0..th {
        let (y0, y1) = (ty * h / th, ((ty + 1) * h / th).max(ty * h / th + 1));
        for tx in 0..tw {
            let (x0, x1) = (tx * w / tw, ((tx + 1) * w / tw).max(tx * w / tw + 1));
            for c in 0..ch {
                let mut sum = 0u64;
                for y in y0..y1 {
                    for x in x0..x1 {
                        sum += u64::from(px[(y as usize * w as usize + x as usize) * ch + c]);
                    }
                }
                out.push((sum / u64::from((y1 - y0) * (x1 - x0))) as u8);
            }
        }
    }
    out
}

impl HostServices for TestHost {
    fn compress_embedded(
        &self,
        request: EmbeddedRequest<'_>,
        _: &dyn ProgressSink,
    ) -> Result<Option<EmbeddedResult>, CodecError> {
        REQUESTS.lock().unwrap().push(Request {
            name: request.name_hint.to_owned(),
            target_format: request.target_format.map(str::to_owned),
            max_dimensions: request.max_dimensions,
            preserve_orientation_tag: request.preserve_orientation_tag,
            threads: request.config.thread_budget(),
        });
        let Some((w, h, ch, px)) = decode_raster(request.data) else { return Ok(None) };
        // As lighter-core's host: the container decides size and placement.
        let mut config = request.config.clone();
        for key in [MAX_SIZE.key, OUTPUT.key, reserved::TARGET_BYTES, reserved::SCALE] {
            config.remove(key);
        }
        let quality = config.quality_override().map_or(75, |q| q.clamp(1.0, 100.0) as u8);
        let to_jpeg = request.target_format.is_some_and(|f| f.eq_ignore_ascii_case("jpeg"));
        let is_jpeg = request.data.starts_with(&[0xFF, 0xD8]);
        // As the images codec: fit the displayed picture inside the bound with its aspect ratio,
        // shrink the stored pixels in place and report the displayed size. (This double writes
        // no orientation tag.)
        let turned = is_jpeg && jpeg_orientation(request.data) >= 5;
        let shown = if turned { (h, w) } else { (w, h) };
        let (w, h, px) = match request.max_dimensions {
            Some((mw, mh)) if shown.0 > mw || shown.1 > mh => {
                let s = (f64::from(mw) / f64::from(shown.0)).min(f64::from(mh) / f64::from(shown.1));
                let side = |v: u32| ((f64::from(v) * s).round() as u32).max(1);
                let (tw, th) = (side(w), side(h));
                (tw, th, shrink(w, h, ch, &px, tw, th))
            }
            _ => (w, h, px),
        };
        let (data, extension) =
            if (is_jpeg || to_jpeg) && config.intensity() != lighter_plugin_sdk::common::Intensity::Lossless {
                (encode_jpeg(w, h, ch, &px, quality), "jpg")
            } else if is_jpeg {
                return Ok(None);
            } else {
                (encode_png(w, h, ch, &px), "png")
            };
        let (width, height) = if turned { (h, w) } else { (w, h) };
        Ok((data.len() < request.data.len()).then(|| EmbeddedResult {
            data,
            extension: extension.into(),
            codec_id: "test-double".into(),
            width: Some(width),
            height: Some(height),
            ssimulacra2: None,
        }))
    }

    fn run_tool(
        &self,
        inv: &ToolInvocation,
        _: &dyn ProgressSink,
        _: Option<&(dyn Fn(&str) + Sync)>,
    ) -> Result<ToolOutput, CodecError> {
        let exe = self.tool_path(&inv.tool).ok_or_else(|| CodecError::EngineUnavailable(inv.tool.clone()))?;
        let out = Command::new(exe).args(&inv.args).output().map_err(|e| CodecError::Tool(e.to_string()))?;
        Ok(ToolOutput { exit_code: out.status.code().unwrap_or(-1), stdout: out.stdout, stderr: out.stderr })
    }

    fn tool_path(&self, tool: &str) -> Option<PathBuf> {
        (tool == "qpdf" && TOOLS.with(Cell::get)).then(qpdf_exe).flatten()
    }

    fn scratch_dir(&self) -> PathBuf {
        std::env::temp_dir()
    }

    fn acquire_hw_video(&self) -> HwVideoPermit {
        HwVideoPermit::unlimited()
    }
}

static INSTALL: Once = Once::new();

pub fn install() {
    INSTALL.call_once(|| {
        let _ = lighter_plugin_sdk::host::install_host(Box::new(TestHost));
    });
}

/// Records progress and previews.
#[derive(Default)]
pub struct Sink {
    pub pages: Mutex<Vec<(f32, f32, u32)>>,
    pub progress: Mutex<Vec<u8>>,
}

impl ProgressSink for Sink {
    fn progress(&self, p: u8) {
        self.progress.lock().unwrap().push(p);
    }
    fn preview(&self, preview: Preview<'_>) {
        if let Preview::PageAspect { width_pt, height_pt, pages } = preview {
            self.pages.lock().unwrap().push((width_pt, height_pt, pages));
        }
    }
}

pub fn bytes(meta: &OutputMeta) -> Vec<u8> {
    match &meta.data {
        OutputData::Bytes(b) => b.clone(),
        OutputData::File(p) => std::fs::read(p).unwrap(),
    }
}

/// Runs a codec on in-memory bytes.
pub fn run(
    codec: &dyn lighter_plugin_sdk::CodecPlugin,
    name: &str,
    data: Vec<u8>,
    config: &ResolvedConfig,
) -> (Result<OutputMeta, CodecError>, Sink) {
    install();
    let dir = tempfile::tempdir().unwrap();
    let input = InputSource::from_bytes(name, data, dir.path());
    let sink = Sink::default();
    let result = codec.compress(&input, config, &sink);
    (result, sink)
}

pub fn config() -> ResolvedConfig {
    ResolvedConfig::new()
}

/// A session with a viewer, which asks for previews.
pub fn with_previews(config: ResolvedConfig) -> ResolvedConfig {
    config.with(reserved::PREVIEW_PX, ParamValue::Number(512.0))
}

pub fn with_target(bytes: u64) -> ResolvedConfig {
    ResolvedConfig::new().with(reserved::TARGET_BYTES, ParamValue::ByteSize(Some(bytes)))
}

/// A smooth photographic gradient with noise.
pub fn photo(width: u32, height: u32, channels: u8) -> Vec<u8> {
    let mut data = Vec::with_capacity((width * height) as usize * usize::from(channels));
    let mut seed = 99u32;
    for y in 0..height {
        for x in 0..width {
            for c in 0..channels {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let fx = f64::from(x) / f64::from(width);
                let fy = f64::from(y) / f64::from(height);
                let v =
                    128.0 + 90.0 * ((fx * 5.0 + f64::from(c)).sin() * (fy * 3.0).cos()) + f64::from((seed >> 16) % 9);
                data.push(v.clamp(0.0, 255.0) as u8);
            }
        }
    }
    data
}

/// A TrueType font with `n` square glyphs of growing size (glyph 0 is .notdef).
pub fn truetype(n: u16) -> Vec<u8> {
    let be16 = |v: &mut Vec<u8>, x: u16| v.extend_from_slice(&x.to_be_bytes());
    let be32 = |v: &mut Vec<u8>, x: u32| v.extend_from_slice(&x.to_be_bytes());
    let (mut glyf, mut loca) = (Vec::new(), Vec::new());
    for g in 0..n {
        be32(&mut loca, glyf.len() as u32);
        let size = 100 + g as i16 * 7;
        for v in [1i16, 0, 0, size, size] {
            glyf.extend_from_slice(&v.to_be_bytes());
        }
        be16(&mut glyf, 3);
        be16(&mut glyf, 0);
        glyf.extend_from_slice(&[1, 1, 1, 1]);
        for v in [0i16, size, 0, -size, 0, 0, size, 0] {
            glyf.extend_from_slice(&v.to_be_bytes());
        }
        glyf.extend(std::iter::repeat_n(0u8, 300));
        while glyf.len() % 4 != 0 {
            glyf.push(0);
        }
    }
    be32(&mut loca, glyf.len() as u32);
    let mut head = Vec::new();
    for x in [0x0001_0000u32, 0x0001_0000, 0, 0x5F0F_3CF5] {
        be32(&mut head, x);
    }
    be16(&mut head, 0);
    be16(&mut head, 1000);
    head.extend_from_slice(&[0; 16]);
    for v in [0u16, 0, 1000, 1000, 0, 8, 2, 1, 0] {
        be16(&mut head, v);
    }
    let mut hhea = Vec::new();
    be32(&mut hhea, 0x0001_0000);
    for v in [800u16, 0xFF38, 0, 1000] {
        be16(&mut hhea, v);
    }
    hhea.extend_from_slice(&[0; 22]);
    be16(&mut hhea, n);
    let mut maxp = Vec::new();
    be32(&mut maxp, 0x0001_0000);
    be16(&mut maxp, n);
    maxp.extend_from_slice(&[0; 26]);
    let mut hmtx = Vec::new();
    for g in 0..n {
        be16(&mut hmtx, 500 + g);
        be16(&mut hmtx, 0);
    }
    let mut post = Vec::new();
    be32(&mut post, 0x0003_0000);
    post.extend_from_slice(&[0; 28]);
    let tables: [(&[u8; 4], Vec<u8>); 7] = [
        (b"glyf", glyf),
        (b"head", head),
        (b"hhea", hhea),
        (b"hmtx", hmtx),
        (b"loca", loca),
        (b"maxp", maxp),
        (b"post", post),
    ];
    let mut font = Vec::new();
    be32(&mut font, 0x0001_0000);
    be16(&mut font, tables.len() as u16);
    font.extend_from_slice(&[0, 0x40, 0, 2, 0, 0x30]);
    let mut body = Vec::new();
    for (tag, data) in &tables {
        font.extend_from_slice(*tag);
        be32(&mut font, 0);
        be32(&mut font, (12 + 16 * tables.len() + body.len()) as u32);
        be32(&mut font, data.len() as u32);
        body.extend_from_slice(data);
        while body.len() % 4 != 0 {
            body.push(0);
        }
    }
    font.extend_from_slice(&body);
    font
}
