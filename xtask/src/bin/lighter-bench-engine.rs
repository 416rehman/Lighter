//! Engine throughput benchmark, run by `cargo xtask bench engine` (which builds the workers and
//! sets `LIGHTER_WORKER_DIR` / `LIGHTER_TOOLS_DIR`).
//!
//! 1. Compression: a generated corpus per group (images, docs, video, audio, misc) goes through
//!    `lighter_core` exactly as the app runs it (codecs in the sandboxed workers and bundled
//!    tools); reports files/s and MB/s of input per group. Outputs are deleted after each group.
//! 2. Discovery: `discovery::walk` over a tree of empty files (best of three warm runs) against
//!    at least 250,000 files/s, then the full session listing path over the same tree.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use lighter_core::config::GlobalDefaults;
use lighter_core::discovery::{self, DirName, DiscoveryOptions, WalkFile, WalkSink};
use lighter_core::files::{FileStatus, FileTable, NO_CODEC, NewFile};
use lighter_core::paths::Paths;
use lighter_core::session::{Engine, EngineOptions, SessionOptions};
use lighter_core::tools::ToolLocator;
use xtask::ui;

/// Warm walk of a large tree.
const WALK_TARGET: f64 = 250_000.0;
/// File table plus cell, per file.
const BYTES_PER_FILE_TARGET: f64 = 64.0;
/// Bump when the generated corpus changes, so cached corpora are regenerated.
const CORPUS_VERSION: u32 = 1;

struct Options {
    dir: PathBuf,
    files: usize,
    walk_files: usize,
    groups: Vec<String>,
    check: bool,
    fresh: bool,
}

fn parse() -> Result<Options> {
    let mut o =
        Options { dir: PathBuf::new(), files: 24, walk_files: 250_000, groups: Vec::new(), check: false, fresh: false };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--dir" => o.dir = value()?.into(),
            "--files" => o.files = value()?.parse().context("--files")?,
            "--walk-files" => o.walk_files = value()?.parse().context("--walk-files")?,
            "--group" => o.groups.push(value()?),
            "--check" => o.check = true,
            "--fresh" => o.fresh = true,
            other => bail!("unknown argument {other:?}"),
        }
    }
    if o.dir.as_os_str().is_empty() {
        bail!("--dir <scratch dir> is required (run through `cargo xtask bench engine`)");
    }
    Ok(o)
}

fn main() {
    codec_images::link();
    codec_docs::link();
    codec_video::link();
    codec_audio::link();
    codec_misc::link();
    if let Err(e) = run() {
        ui::error(&e);
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let o = parse()?;
    std::fs::create_dir_all(&o.dir)?;
    let tools = ToolLocator::discover();
    let ffmpeg = tools.path("ffmpeg");
    let home = o.dir.join("home");
    let _ = std::fs::remove_dir_all(&home);
    let engine = Engine::new(EngineOptions {
        paths: Some(Paths::rooted(home.clone())),
        load_plugins: false,
        global: Some(GlobalDefaults::new()),
        tools: Some(tools),
        ..Default::default()
    })
    .context("starting the engine")?;
    let threads = engine.scheduler().sizes();
    ui::note(format!(
        "{} compute threads, {} I/O threads; codecs run in {}",
        threads.compute_threads,
        threads.io_threads,
        std::env::var("LIGHTER_WORKER_DIR").unwrap_or_else(|_| "workers next to this executable".to_owned())
    ));

    let corpus = o.dir.join(format!("corpus-v{CORPUS_VERSION}-{}", o.files));
    if o.fresh || !corpus.join(".complete").is_file() {
        let _ = std::fs::remove_dir_all(&corpus);
        ui::status("Generating", format!("{} files per format in {}", o.files, ui::path(&corpus)));
        generate_corpus(&corpus, o.files, ffmpeg.as_deref())?;
        std::fs::write(corpus.join(".complete"), b"")?;
    }

    let mut table = ui::Table::new(&[
        ("group", false),
        ("files", true),
        ("input", true),
        ("output", true),
        ("saved", true),
        ("time", true),
        ("files/s", true),
        ("MB/s", true),
        ("done", true),
        ("optimal", true),
        ("failed", true),
    ]);
    let mut failures = Vec::new();
    for group in lighter_plugin_sdk::groups::BUILTIN {
        if !o.groups.is_empty() && !o.groups.iter().any(|g| g == group) {
            continue;
        }
        let dir = corpus.join(group);
        if !dir.is_dir() {
            ui::warn(format!("no {group} corpus (video needs the bundled FFmpeg: run `cargo xtask fetch-deps`)"));
            continue;
        }
        ui::status("Compressing", format!("{group} corpus"));
        let session = engine.create_session(SessionOptions::default());
        let start = Instant::now();
        session.add_paths([dir.clone()]);
        if !session.wait_idle(Duration::from_secs(1800)) {
            session.cancel();
            bail!("{group}: not finished after 30 minutes");
        }
        let elapsed = start.elapsed().as_secs_f64();
        let t = session.totals();
        let infos = session.files(0..session.len());
        for info in &infos {
            if let Some(out) = &info.output {
                std::fs::remove_file(out).with_context(|| format!("removing benchmark output {}", out.display()))?;
            }
            if info.status == FileStatus::Failed {
                failures.push(format!(
                    "{group}/{}: {}",
                    info.name.to_string_lossy(),
                    info.error.as_deref().unwrap_or("failed")
                ));
            }
        }
        let processed = t.done + t.optimal + t.failed;
        table.row(vec![
            group.to_owned(),
            processed.to_string(),
            ui::bytes(t.bytes_before),
            ui::bytes(t.bytes_after),
            format!("{:.1}%", 100.0 * t.saved() as f64 / t.bytes_before.max(1) as f64),
            format!("{elapsed:.2} s"),
            format!("{:.1}", processed as f64 / elapsed),
            format!("{:.1}", t.bytes_before as f64 / 1e6 / elapsed),
            t.done.to_string(),
            t.optimal.to_string(),
            t.failed.to_string(),
        ]);
        if t.unsupported > 0 {
            ui::warn(format!("{group}: {} generated files were not recognised by any codec", t.unsupported));
        }
    }
    println!();
    table.print();
    for failure in failures.iter().take(10) {
        ui::warn(failure);
    }

    let (walk, bytes_per_file) = walk_benchmark(&engine, &o)?;
    let _ = std::fs::remove_dir_all(&home);
    if o.check {
        if walk < WALK_TARGET {
            bail!("walk rate {walk:.0} files/s is below the spec target of {WALK_TARGET:.0} files/s");
        }
        if bytes_per_file > BYTES_PER_FILE_TARGET {
            bail!(
                "the file table uses {bytes_per_file:.1} bytes per file, over the {BYTES_PER_FILE_TARGET:.0}-byte budget"
            );
        }
        if !failures.is_empty() {
            bail!("{} files failed to compress", failures.len());
        }
    }
    Ok(())
}

struct TableSink(FileTable);

impl WalkSink for TableSink {
    fn directory(&mut self, dir: DirName<'_>) -> Option<u32> {
        match dir {
            DirName::Root(p) => self.0.intern_root_dir(p).ok(),
            DirName::Child { parent, name } => self.0.add_subdir(parent, name).ok(),
        }
    }
    fn files(&mut self, dir: u32, files: &[WalkFile]) {
        for f in files {
            let _ = self.0.push(NewFile { dir, name: &f.name, size: f.size, group: 0, codec: NO_CODEC, flags: 0 });
        }
    }
    fn explicit_file(&mut self, _path: &Path, _size: u64) {}
}

/// Returns the best walk rate (files/s) and the file table's bytes per file.
fn walk_benchmark(engine: &Engine, o: &Options) -> Result<(f64, f64)> {
    let root = o.dir.join(format!("walk-{}", o.walk_files));
    if o.fresh || !root.join(".complete").is_file() {
        let _ = std::fs::remove_dir_all(&root);
        let start = Instant::now();
        generate_tree(&root, o.walk_files)?;
        std::fs::write(root.join(".complete"), b"")?;
        ui::status(
            "Generated",
            format!("{} empty files in {:.1} s ({})", o.walk_files, start.elapsed().as_secs_f64(), ui::path(&root)),
        );
    }
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, 16);
    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build()?;
    let mut best = Duration::MAX;
    let mut files = 0;
    let mut table = FileTable::new();
    // One cold-cache warm-up, then three measured runs.
    for run in 0..4 {
        let mut sink = TableSink(FileTable::new());
        let start = Instant::now();
        let report =
            discovery::walk(&pool, std::slice::from_ref(&root), DiscoveryOptions::default(), Arc::default(), &mut sink);
        let elapsed = start.elapsed();
        if let Some(e) = report.errors.first() {
            bail!("walking {}: {e:?}", root.display());
        }
        files = report.files;
        table = sink.0;
        if run > 0 {
            best = best.min(elapsed);
        }
    }
    table.shrink_to_fit();
    // The session keeps one packed 4-byte cell per file next to the table.
    let bytes_per_file = table.memory().total as f64 / f64::from(table.len().max(1)) + 4.0;
    let rate = files as f64 / best.as_secs_f64();

    let session = engine.create_session(SessionOptions { auto_start: false, ..SessionOptions::default() });
    let start = Instant::now();
    session.add_paths([root.clone()]);
    if !session.wait_idle(Duration::from_secs(600)) {
        bail!("listing {} did not finish in 10 minutes", root.display());
    }
    let listing_time = start.elapsed().as_secs_f64();
    let listed = session.len();
    drop(session);

    println!();
    let mut report = ui::Table::new(&[
        ("discovery", false),
        ("files", true),
        ("time", true),
        ("files/s", true),
        ("target", true),
        ("", false),
    ]);
    report.row(vec![
        format!("walk (best of 3, {threads} threads)"),
        files.to_string(),
        format!("{:.3} s", best.as_secs_f64()),
        format!("{rate:.0}"),
        format!("{WALK_TARGET:.0}"),
        if rate >= WALK_TARGET { "meets target".to_owned() } else { "below target".to_owned() },
    ]);
    report.row(vec![
        "session listing (walk + table + identify)".to_owned(),
        listed.to_string(),
        format!("{listing_time:.3} s"),
        format!("{:.0}", f64::from(listed) / listing_time),
        String::new(),
        String::new(),
    ]);
    report.print();
    println!(
        "file table: {bytes_per_file:.1} bytes per file including the cell ({})",
        if bytes_per_file <= BYTES_PER_FILE_TARGET { "within the 64-byte budget" } else { "over the 64-byte budget" }
    );
    Ok((rate, bytes_per_file))
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn generate_tree(root: &Path, files: usize) -> Result<()> {
    const EXTS: [&str; 10] = ["jpg", "png", "pdf", "mp4", "txt", "json", "docx", "wav", "svg", "gif"];
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let per_dir = 1000;
    let mut n = 0;
    'outer: for a in 0.. {
        for b in 0..50 {
            let dir = root.join(format!("{a:03}")).join(format!("album {b:03}"));
            std::fs::create_dir_all(&dir)?;
            for _ in 0..per_dir {
                let len = 6 + rng.below(23) as usize;
                let stem: String = (0..len).map(|_| (b'a' + rng.below(26) as u8) as char).collect();
                let ext = EXTS[rng.below(EXTS.len() as u64) as usize];
                std::fs::File::create(dir.join(format!("{stem}_{}.{ext}", n % per_dir)))?;
                n += 1;
                if n == files {
                    break 'outer;
                }
            }
        }
    }
    Ok(())
}

fn generate_corpus(root: &Path, count: usize, ffmpeg: Option<&Path>) -> Result<()> {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for group in ["images", "docs", "audio", "misc"] {
        std::fs::create_dir_all(root.join(group))?;
    }
    for i in 0..count {
        let (w, h) = (480 + 32 * (i % 5) as u32, 320 + 16 * (i % 7) as u32);
        let pixels = image_pixels(&mut rng, w, h);
        write_png(&root.join(format!("images/photo-{i:03}.png")), w, h, &pixels)?;
        jpeg_encoder::Encoder::new_file(root.join(format!("images/photo-{i:03}.jpg")), 95)?.encode(
            &pixels,
            w as u16,
            h as u16,
            jpeg_encoder::ColorType::Rgb,
        )?;
        std::fs::write(root.join(format!("images/drawing-{i:03}.svg")), svg(&mut rng))?;

        let png_bytes = {
            let mut buf = Vec::new();
            encode_png(&mut buf, w, h, &pixels)?;
            buf
        };
        std::fs::write(root.join(format!("docs/report-{i:03}.docx")), docx(&mut rng, &png_bytes)?)?;
        std::fs::write(root.join(format!("docs/report-{i:03}.pdf")), pdf(&mut rng, 6))?;

        std::fs::write(root.join(format!("audio/take-{i:03}.wav")), wav(&mut rng, 3))?;

        std::fs::write(root.join(format!("misc/data-{i:03}.json")), json(&mut rng))?;
        std::fs::write(root.join(format!("misc/feed-{i:03}.xml")), xml(&mut rng))?;
        std::fs::write(root.join(format!("misc/logs-{i:03}.gz")), gzip_fast(&text_lines(&mut rng, 4000))?)?;
    }
    if let Some(ffmpeg) = ffmpeg {
        std::fs::create_dir_all(root.join("video"))?;
        let clips = count.div_ceil(4).max(1);
        for i in 0..clips {
            let out = root.join(format!("video/clip-{i:03}.mp4"));
            let status = std::process::Command::new(ffmpeg)
                .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y", "-f", "lavfi", "-i"])
                .arg(format!("testsrc2=size=640x360:rate=30:duration=3,noise=alls={}:allf=t", 4 + i % 8))
                .args(["-c:v", "libx264", "-preset", "ultrafast", "-crf", "8", "-pix_fmt", "yuv420p"])
                .arg(&out)
                .status()
                .with_context(|| format!("starting {}", ffmpeg.display()))?;
            if !status.success() {
                bail!("{} could not generate {} ({status})", ffmpeg.display(), out.display());
            }
        }
    }
    Ok(())
}

/// A smooth gradient photo-like image with mild noise: compressible, but not trivially.
fn image_pixels(rng: &mut Rng, w: u32, h: u32) -> Vec<u8> {
    let (fx, fy) = (rng.below(5) as f32 + 1.0, rng.below(5) as f32 + 1.0);
    let mut out = Vec::with_capacity((w * h * 3) as usize);
    for y in 0..h {
        for x in 0..w {
            let (u, v) = (x as f32 / w as f32, y as f32 / h as f32);
            let noise = (rng.below(9) as f32) - 4.0;
            let r = 128.0 + 100.0 * (u * fx * 3.1).sin() + noise;
            let g = 128.0 + 100.0 * (v * fy * 2.7).cos() + noise;
            let b = 128.0 + 90.0 * ((u + v) * 4.0).sin() + noise;
            out.extend([r, g, b].map(|c| c.clamp(0.0, 255.0) as u8));
        }
    }
    out
}

fn encode_png(out: &mut Vec<u8>, w: u32, h: u32, pixels: &[u8]) -> Result<()> {
    let mut encoder = png::Encoder::new(out, w, h);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    encoder.write_header()?.write_image_data(pixels)?;
    Ok(())
}

fn write_png(path: &Path, w: u32, h: u32, pixels: &[u8]) -> Result<()> {
    let mut buf = Vec::new();
    encode_png(&mut buf, w, h, pixels)?;
    std::fs::write(path, buf)?;
    Ok(())
}

const WORDS: [&str; 16] = [
    "lighter",
    "compress",
    "archive",
    "photo",
    "budget",
    "quarterly",
    "review",
    "summary",
    "forecast",
    "invoice",
    "schedule",
    "design",
    "release",
    "feedback",
    "pipeline",
    "milestone",
];

fn sentence(rng: &mut Rng, words: usize) -> String {
    (0..words).map(|_| WORDS[rng.below(WORDS.len() as u64) as usize]).collect::<Vec<_>>().join(" ")
}

fn text_lines(rng: &mut Rng, lines: usize) -> String {
    (0..lines)
        .map(|i| {
            format!(
                "2026-12-11T10:{:02}:{:02}Z INFO request {i} {} status=200\n",
                i / 60 % 60,
                i % 60,
                sentence(rng, 6)
            )
        })
        .collect()
}

fn svg(rng: &mut Rng) -> String {
    let mut s = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"no\"?>\n<!-- Generator: benchmark corpus -->\n\
         <svg xmlns=\"http://www.w3.org/2000/svg\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" width=\"800.000000\" height=\"600.000000\" viewBox=\"0 0 800 600\">\n\
         <metadata>\n  <description>generated drawing</description>\n</metadata>\n<g id=\"layer1\">\n",
    );
    for i in 0..200 {
        let (x, y, r) = (rng.below(800), rng.below(600), 4 + rng.below(40));
        s.push_str(&format!(
            "    <circle id=\"circle{i}\" cx=\"{x}.000000\" cy=\"{y}.000000\" r=\"{r}.000000\" style=\"fill:#{:06x};fill-opacity:1.000000;stroke:none\" />\n",
            rng.below(0xffffff)
        ));
    }
    s.push_str("</g>\n</svg>\n");
    s
}

fn docx(rng: &mut Rng, image: &[u8]) -> Result<Vec<u8>> {
    use zip::write::SimpleFileOptions;
    let mut out = std::io::Cursor::new(Vec::new());
    let mut zip = zip::ZipWriter::new(&mut out);
    let stored = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let files: [(&str, String); 4] = [
        (
            "[Content_Types].xml",
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/><Default Extension=\"xml\" ContentType=\"application/xml\"/><Default Extension=\"png\" ContentType=\"image/png\"/><Override PartName=\"/word/document.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml\"/></Types>".to_owned(),
        ),
        (
            "_rels/.rels",
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"word/document.xml\"/></Relationships>".to_owned(),
        ),
        (
            "word/_rels/document.xml.rels",
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId5\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/image\" Target=\"media/image1.png\"/></Relationships>".to_owned(),
        ),
        ("word/document.xml", {
            let mut body = String::from(
                "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body>",
            );
            for _ in 0..400 {
                body.push_str(&format!("<w:p><w:r><w:t>{}</w:t></w:r></w:p>", sentence(rng, 14)));
            }
            body.push_str("</w:body></w:document>");
            body
        }),
    ];
    for (name, text) in files {
        zip.start_file(name, stored)?;
        zip.write_all(text.as_bytes())?;
    }
    zip.start_file("word/media/image1.png", stored)?;
    zip.write_all(image)?;
    zip.finish()?;
    Ok(out.into_inner())
}

/// A valid PDF with uncompressed content streams (what qpdf recompresses).
fn pdf(rng: &mut Rng, pages: usize) -> Vec<u8> {
    let mut objects: Vec<String> = Vec::new();
    let page_ids: Vec<usize> = (0..pages).map(|p| 4 + p * 2).collect();
    objects.push("<< /Type /Catalog /Pages 2 0 R >>".to_owned());
    let kids = page_ids.iter().map(|id| format!("{id} 0 R")).collect::<Vec<_>>().join(" ");
    objects.push(format!("<< /Type /Pages /Kids [{kids}] /Count {pages} >>"));
    objects.push("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned());
    for (p, id) in page_ids.iter().enumerate() {
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",
            id + 1
        ));
        let mut content = String::from("BT /F1 10 Tf 12 TL 50 750 Td\n");
        content.push_str(&format!("(Page {}) Tj T*\n", p + 1));
        for _ in 0..55 {
            content.push_str(&format!("({}) Tj T*\n", sentence(rng, 10)));
        }
        content.push_str("ET\n");
        objects.push(format!("<< /Length {} >>\nstream\n{content}endstream", content.len()));
    }
    let mut out = String::from("%PDF-1.7\n");
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.push_str(&format!("{} 0 obj\n{body}\nendobj\n", i + 1));
    }
    let xref = out.len();
    out.push_str(&format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1));
    for offset in offsets {
        out.push_str(&format!("{offset:010} 00000 n \n"));
    }
    out.push_str(&format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1));
    out.into_bytes()
}

fn wav(rng: &mut Rng, seconds: u32) -> Vec<u8> {
    let rate = 44_100u32;
    let frames = rate * seconds;
    let data_len = frames * 4;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 4).to_le_bytes());
    out.extend_from_slice(&4u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    let base = 220.0 + rng.below(440) as f32;
    for n in 0..frames {
        let t = n as f32 / rate as f32;
        let tone =
            (t * base * std::f32::consts::TAU).sin() * 0.4 + (t * base * 1.5 * std::f32::consts::TAU).sin() * 0.2;
        let noise = (rng.below(200) as f32 - 100.0) / 20_000.0;
        let left = ((tone + noise) * 32_000.0) as i16;
        let right = ((tone * 0.8 - noise) * 32_000.0) as i16;
        out.extend_from_slice(&left.to_le_bytes());
        out.extend_from_slice(&right.to_le_bytes());
    }
    out
}

fn json(rng: &mut Rng) -> String {
    let mut s = String::from("{\n    \"items\": [\n");
    for i in 0..600 {
        s.push_str(&format!(
            "        {{\n            \"id\": {i},\n            \"title\": \"{}\",\n            \"price\": {}.{:02},\n            \"tags\": [\"{}\", \"{}\"]\n        }}{}\n",
            sentence(rng, 4),
            rng.below(500),
            rng.below(100),
            WORDS[rng.below(16) as usize],
            WORDS[rng.below(16) as usize],
            if i == 599 { "" } else { "," }
        ));
    }
    s.push_str("    ]\n}\n");
    s
}

fn xml(rng: &mut Rng) -> String {
    let mut s = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!-- benchmark feed -->\n<feed>\n");
    for i in 0..500 {
        s.push_str(&format!(
            "    <entry id=\"{i}\">\n        <title>{}</title>\n        <summary>   {}   </summary>\n    </entry>\n",
            sentence(rng, 5),
            sentence(rng, 18)
        ));
    }
    s.push_str("</feed>\n");
    s
}

fn gzip_fast(text: &str) -> Result<Vec<u8>> {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(text.as_bytes())?;
    Ok(gz.finish()?)
}
