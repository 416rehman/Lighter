//! Shared test harness: runs the built `lighter` with private config, data, cache and IPC
//! endpoint, in temp folders under the target directory, and generates real files.

#![allow(dead_code)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
#[cfg(windows)]
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

pub const BIN: &str = env!("CARGO_BIN_EXE_lighter");

#[cfg(windows)]
static COUNTER: AtomicU32 = AtomicU32::new(0);

/// A private Lighter installation for one test.
pub struct Env {
    pub root: tempfile::TempDir,
    pub endpoint: String,
    /// The Unix socket's folder: in the system temp folder, since socket paths are short.
    _socket_dir: Option<tempfile::TempDir>,
}

impl Env {
    pub fn new(name: &str) -> Env {
        let base = std::env::var_os("LIGHTER_TEST_SCRATCH")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("lighter-cli"));
        std::fs::create_dir_all(&base).expect("scratch root");
        let root = tempfile::Builder::new().prefix(&format!("{name}-")).tempdir_in(&base).expect("temp dir");
        #[cfg(windows)]
        let (endpoint, socket_dir) =
            (format!("lighter-test-{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)), None);
        #[cfg(unix)]
        let (endpoint, socket_dir) = {
            // Created private (0700), removed with the Env.
            let dir = tempfile::Builder::new().prefix("lt-").tempdir().expect("socket dir");
            (dir.path().join("ipc.sock").to_string_lossy().into_owned(), Some(dir))
        };
        for d in ["config", "data", "cache", "files"] {
            std::fs::create_dir_all(root.path().join(d)).expect("dir");
        }
        Env { root, endpoint, _socket_dir: socket_dir }
    }

    pub fn files(&self) -> PathBuf {
        self.root.path().join("files")
    }

    pub fn config_dir(&self) -> PathBuf {
        self.root.path().join("config")
    }

    pub fn data_dir(&self) -> PathBuf {
        self.root.path().join("data")
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.root.path().join("cache")
    }

    pub fn command(&self) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.env("LIGHTER_CONFIG_DIR", self.config_dir())
            .env("LIGHTER_DATA_DIR", self.data_dir())
            .env("LIGHTER_CACHE_DIR", self.cache_dir())
            .env("LIGHTER_IPC_ENDPOINT", &self.endpoint)
            .env("NO_COLOR", "1")
            .env_remove("LIGHTER_LOG")
            .current_dir(self.root.path())
            .stdin(Stdio::null());
        cmd
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().expect("run lighter")
    }

    pub fn spawn(&self, args: &[&str]) -> Child {
        self.command().args(args).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("spawn lighter")
    }

    pub fn write(&self, rel: &str, bytes: &[u8]) -> PathBuf {
        let p = self.files().join(rel);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(&p, bytes).expect("write");
        p
    }
}

/// True when a desktop app sits next to the tested binary, so tests that expect it to be
/// missing would start it instead.
pub fn desktop_app_beside() -> bool {
    let name = if cfg!(windows) { "lighter-app.exe" } else { "lighter-app" };
    Path::new(BIN).with_file_name(name).exists()
}

pub fn code(o: &Output) -> i32 {
    o.status.code().unwrap_or(-1)
}

pub fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

pub fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// Parses NDJSON; every line must be one JSON object.
pub fn ndjson(text: &str) -> Vec<Value> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("not JSON ({e}): {l}")))
        .collect()
}

pub fn records(lines: &[Value]) -> Vec<&Value> {
    lines.iter().filter(|v| v["type"] == "file").collect()
}

pub fn summary(lines: &[Value]) -> &Value {
    let s = lines.last().expect("output");
    assert_eq!(s["type"], "summary", "last line is the summary: {s}");
    s
}

pub fn wait_for(what: &str, timeout: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The bundled ffmpeg, when the run has tools (`LIGHTER_TOOLS_DIR`).
pub fn ffmpeg() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("LIGHTER_TOOLS_DIR")?);
    let exe = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    [dir.join("ffmpeg").join(exe), dir.join(exe)].into_iter().find(|p| p.is_file())
}

pub fn qpdf_available() -> bool {
    let Some(dir) = std::env::var_os("LIGHTER_TOOLS_DIR").map(PathBuf::from) else { return false };
    let exe = if cfg!(windows) { "qpdf.exe" } else { "qpdf" };
    dir.join("qpdf").join(exe).is_file() || dir.join("qpdf").join("bin").join(exe).is_file() || dir.join(exe).is_file()
}

/// Runs ffmpeg to generate a test file.
pub fn ffmpeg_make(args: &[&str], out: &Path) -> bool {
    let Some(ffmpeg) = ffmpeg() else { return false };
    let status = Command::new(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .arg(out)
        .stdin(Stdio::null())
        .status()
        .expect("run ffmpeg");
    status.success() && out.is_file()
}

// ---------------------------------------------------------------------------------------------
// Generated files
// ---------------------------------------------------------------------------------------------

pub fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
        }
        *slot = c;
    }
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc = table[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

/// Deflate with stored (uncompressed) blocks only.
pub fn deflate_stored(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + data.len() / 65535 * 5 + 5);
    let chunks: Vec<&[u8]> = if data.is_empty() { vec![&[][..]] } else { data.chunks(65535).collect() };
    for (i, chunk) in chunks.iter().enumerate() {
        out.push(u8::from(i + 1 == chunks.len()));
        let len = chunk.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    out
}

pub fn gzip_stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255];
    out.extend(deflate_stored(data));
    out.extend_from_slice(&crc32(data).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

/// A zip archive with stored entries.
pub fn zip_stored(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let offset = out.len() as u32;
        let crc = crc32(data);
        let header = |sig: u32, central: bool| {
            let mut h = Vec::new();
            h.extend_from_slice(&sig.to_le_bytes());
            if central {
                h.extend_from_slice(&20u16.to_le_bytes());
            }
            h.extend_from_slice(&20u16.to_le_bytes());
            h.extend_from_slice(&0u16.to_le_bytes());
            h.extend_from_slice(&0u16.to_le_bytes()); // stored
            h.extend_from_slice(&0u16.to_le_bytes());
            h.extend_from_slice(&0x21u16.to_le_bytes());
            h.extend_from_slice(&crc.to_le_bytes());
            h.extend_from_slice(&(data.len() as u32).to_le_bytes());
            h.extend_from_slice(&(data.len() as u32).to_le_bytes());
            h.extend_from_slice(&(name.len() as u16).to_le_bytes());
            h.extend_from_slice(&0u16.to_le_bytes());
            if central {
                h.extend_from_slice(&0u16.to_le_bytes());
                h.extend_from_slice(&0u16.to_le_bytes());
                h.extend_from_slice(&0u16.to_le_bytes());
                h.extend_from_slice(&0u32.to_le_bytes());
                h.extend_from_slice(&offset.to_le_bytes());
            }
            h.extend_from_slice(name.as_bytes());
            h
        };
        out.extend(header(0x0403_4b50, false));
        out.extend_from_slice(data);
        central.extend(header(0x0201_4b50, true));
    }
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// A minimal Word document (stored zip) with a lot of repetitive text.
pub fn docx() -> Vec<u8> {
    let types = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#;
    let rels = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#;
    let mut doc = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>"#,
    );
    for i in 0..400 {
        doc.push_str(&format!(
            "<w:p><w:r><w:t>Paragraph {i}: the quick brown fox jumps over the lazy dog.</w:t></w:r></w:p>"
        ));
    }
    doc.push_str("</w:body></w:document>");
    zip_stored(&[("[Content_Types].xml", types), ("_rels/.rels", rels), ("word/document.xml", doc.as_bytes())])
}

/// A one-page PDF whose content stream is uncompressed.
pub fn pdf() -> Vec<u8> {
    let mut content = String::from("BT /F1 10 Tf 40 800 Td 12 TL\n");
    for i in 0..300 {
        content.push_str(&format!("(Line {i}: the quick brown fox jumps over the lazy dog) Tj T*\n"));
    }
    content.push_str("ET\n");
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>"
            .to_owned(),
        format!("<< /Length {} >>\nstream\n{content}endstream", content.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
    ];
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, obj) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{obj}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
    for o in offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).as_bytes(),
    );
    out
}

/// One second of a 440 Hz stereo sine, 16-bit PCM WAV.
pub fn wav() -> Vec<u8> {
    let rate = 44_100u32;
    let frames = rate;
    let mut data = Vec::with_capacity(frames as usize * 4);
    for i in 0..frames {
        let s = ((i as f64 / rate as f64 * 440.0 * std::f64::consts::TAU).sin() * 12_000.0) as i16;
        data.extend_from_slice(&s.to_le_bytes());
        data.extend_from_slice(&s.to_le_bytes());
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 4).to_le_bytes());
    out.extend_from_slice(&4u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend(data);
    out
}

fn gradient(w: u32, h: u32) -> image::RgbImage {
    image::RgbImage::from_fn(w, h, |x, y| image::Rgb([(x * 255 / w) as u8, (y * 255 / h) as u8, ((x + y) % 256) as u8]))
}

/// A PNG written with fast, weak compression.
pub fn png() -> Vec<u8> {
    use image::ImageEncoder;
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    let img = gradient(160, 120);
    let mut out = Vec::new();
    PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::NoFilter)
        .write_image(img.as_raw(), 160, 120, image::ExtendedColorType::Rgb8)
        .expect("encode png");
    out
}

/// A JPEG at quality 98.
pub fn jpeg() -> Vec<u8> {
    use image::codecs::jpeg::JpegEncoder;
    let img = gradient(320, 240);
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, 98).encode_image(&img).expect("encode jpeg");
    out
}

/// A 24-bit BMP.
pub fn bmp() -> Vec<u8> {
    let (w, h) = (96u32, 64u32);
    let row = (w * 3).div_ceil(4) * 4;
    let mut out = Vec::new();
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(54 + row * h).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&(row * h).to_le_bytes());
    out.extend_from_slice(&[0; 16]);
    for y in 0..h {
        let mut line = Vec::with_capacity(row as usize);
        for x in 0..w {
            line.extend_from_slice(&[(x * 2) as u8, (y * 3) as u8, 128]);
        }
        line.resize(row as usize, 0);
        out.extend(line);
    }
    out
}

pub fn svg() -> Vec<u8> {
    let mut s = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!-- Generator: a test -->\n<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"200\" height=\"200\" viewBox=\"0 0 200 200\">\n",
    );
    for i in 0..40 {
        s.push_str(&format!(
            "    <rect x=\"{:.6}\" y=\"{:.6}\" width=\"10.000000\" height=\"10.000000\" fill=\"#ff0000\" />\n",
            i as f64 * 4.0,
            i as f64 * 3.0
        ));
    }
    s.push_str("</svg>\n");
    s.into_bytes()
}

/// Pretty-printed JSON with plenty of whitespace.
pub fn json(seed: usize) -> Vec<u8> {
    let items: Vec<Value> = (0..20)
        .map(|i| serde_json::json!({ "id": seed * 100 + i, "name": format!("item number {i}"), "tags": ["a", "b", "c"] }))
        .collect();
    serde_json::to_vec_pretty(&serde_json::json!({ "seed": seed, "items": items })).expect("json")
}

pub fn xml() -> Vec<u8> {
    let mut s = String::from("<?xml version=\"1.0\"?>\n<!-- comment -->\n<root>\n");
    for i in 0..200 {
        s.push_str(&format!("    <entry id=\"{i}\">\n        <value>   {i}   </value>\n    </entry>\n"));
    }
    s.push_str("</root>\n");
    s.into_bytes()
}

/// Bytes no codec claims.
pub fn unknown() -> Vec<u8> {
    let mut v = b"LIGHTER-TEST-UNKNOWN-FORMAT\0".to_vec();
    v.extend((0..4000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8));
    v
}

/// Empties this test's own files out of the Recycle Bin / Trash (items whose original folder
/// is inside the test's temp folder); nothing else there is touched. macOS has no API to list
/// the Trash, so tests there leave nothing in it by undoing their overwrites.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
pub fn purge_trashed(root: &Path) {
    let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let ours: Vec<_> = trash::os_limited::list()
        .unwrap_or_default()
        .into_iter()
        .filter(|item| {
            let parent = Path::new(&item.original_parent);
            parent.starts_with(root) || parent.starts_with(&canonical)
        })
        .collect();
    if !ours.is_empty() {
        trash::os_limited::purge_all(ours).expect("purge test files from the trash");
    }
}

#[cfg(not(any(windows, all(unix, not(target_os = "macos")))))]
pub fn purge_trashed(_root: &Path) {}

/// Kills a child we started, ignoring one that already exited.
pub fn kill(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Reads a child's stdout to the end on a thread.
pub fn collect_stdout(child: &mut Child) -> std::thread::JoinHandle<String> {
    let mut out = child.stdout.take().expect("piped stdout");
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = std::io::Read::read_to_string(&mut out, &mut s);
        s
    })
}

pub fn collect_stderr(child: &mut Child) -> std::thread::JoinHandle<String> {
    let mut err = child.stderr.take().expect("piped stderr");
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = std::io::Read::read_to_string(&mut err, &mut s);
        s
    })
}

/// Writes `data` to a child's stdin and closes it.
pub fn feed(child: &mut Child, data: Vec<u8>) -> std::thread::JoinHandle<()> {
    let mut stdin = child.stdin.take().expect("piped stdin");
    std::thread::spawn(move || {
        let _ = stdin.write_all(&data);
    })
}
