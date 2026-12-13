use std::io::{Cursor, Read, Write};
use std::sync::atomic::{AtomicUsize, Ordering};

use ::zip::write::SimpleFileOptions;
use ::zip::{AesMode, CompressionMethod, DateTime, ZipArchive, ZipWriter};
use lighter_plugin_sdk::{NullSink, OutputData, ParamValue};

use super::*;
use crate::common::testing::{ThreadSink, cancelled_sink};

fn text(len: usize, seed: u32) -> Vec<u8> {
    let words = ["alpha ", "beta ", "gamma ", "delta ", "lighter ", "zip ", "entry\n"];
    let mut state = seed | 1;
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        out.extend_from_slice(words[(state % 7) as usize].as_bytes());
    }
    out.truncate(len);
    out
}

fn run(name: &str, data: Vec<u8>, config: &ResolvedConfig) -> Result<(Vec<u8>, Vec<String>), CodecError> {
    let dir = tempfile::tempdir().unwrap();
    let input = InputSource::from_bytes(name, data, dir.path());
    let out = ZipCodec.compress(&input, config, &NullSink)?;
    assert_eq!(out.extension, input.extension());
    let bytes = match out.data {
        OutputData::Bytes(b) => b,
        OutputData::File(p) => std::fs::read(p).unwrap(),
    };
    Ok((bytes, out.notes))
}

struct Contents {
    name: String,
    data: Vec<u8>,
    modified: Option<(u16, u16)>,
    mode: Option<u32>,
    method: CompressionMethod,
}

fn read_all(zip: &[u8]) -> (Vec<Contents>, Vec<u8>) {
    let mut archive = ZipArchive::new(Cursor::new(zip)).unwrap();
    let comment = archive.comment().to_vec();
    let mut out = Vec::new();
    for i in 0..archive.len() {
        let mut file = archive.by_index(i).unwrap();
        let mut data = Vec::new();
        file.read_to_end(&mut data).unwrap();
        out.push(Contents {
            name: file.name().unwrap().into_owned(),
            data,
            modified: file.last_modified().map(<(u16, u16)>::from),
            mode: file.unix_mode(),
            method: file.compression(),
        });
    }
    (out, comment)
}

fn assert_same(before: &[u8], after: &[u8]) {
    let (a, ca) = read_all(before);
    let (b, cb) = read_all(after);
    assert_eq!(ca, cb, "archive comment");
    assert_eq!(a.len(), b.len());
    for (x, y) in a.iter().zip(&b) {
        assert_eq!(x.name, y.name);
        assert_eq!(x.data, y.data, "{}", x.name);
        assert_eq!(x.modified, y.modified, "{}", x.name);
        assert_eq!(x.mode, y.mode, "{}", x.name);
    }
}

fn sample_zip() -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let when = DateTime::from_date_and_time(2021, 7, 14, 9, 30, 12).unwrap();
    let fast = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(1))
        .last_modified_time(when)
        .unix_permissions(0o640);
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored).unix_permissions(0o755);
    writer.add_directory("docs/", stored).unwrap();
    writer.start_file("docs/readme.txt", fast).unwrap();
    writer.write_all(&text(40_000, 1)).unwrap();
    writer.start_file("data/table.json", stored).unwrap();
    writer.write_all(&b"{\"row\": [1, 2, 3], \"name\": \"lighter\"},\n".repeat(600)).unwrap();
    writer.start_file("ünïcödé/名前.txt", fast).unwrap();
    writer.write_all(&text(15_000, 2)).unwrap();
    writer.start_file("empty.txt", fast).unwrap();
    writer.start_file("tiny.txt", stored).unwrap();
    writer.write_all(b"hi").unwrap();
    writer.set_comment("archive comment ✓").unwrap();
    writer.finish().unwrap().into_inner()
}

#[test]
fn rewrites_entries_and_keeps_metadata() {
    let original = sample_zip();
    let (out, _) = run("bundle.zip", original.clone(), &ResolvedConfig::new()).unwrap();
    assert!(out.len() < original.len(), "{} >= {}", out.len(), original.len());
    assert_same(&original, &out);
    let (contents, _) = read_all(&out);
    let json = contents.iter().find(|c| c.name == "data/table.json").unwrap();
    assert_eq!(json.method, CompressionMethod::Deflated, "compressible stored entry is deflated");
    let tiny = contents.iter().find(|c| c.name == "tiny.txt").unwrap();
    assert_eq!(tiny.method, CompressionMethod::Stored, "deflating 2 bytes would grow them");

    let again = run("bundle.zip", out, &ResolvedConfig::new()).unwrap_err();
    assert!(matches!(again, CodecError::AlreadyOptimal(ref m) if m.contains("already")), "second pass: {again:?}");
}

#[test]
fn data_descriptors_and_streamed_archives() {
    let mut writer = ZipWriter::new_stream(Vec::new());
    let options =
        SimpleFileOptions::default().compression_method(CompressionMethod::Deflated).compression_level(Some(1));
    writer.start_file("a.txt", options).unwrap();
    writer.write_all(&text(50_000, 3)).unwrap();
    writer.start_file("b.txt", options).unwrap();
    writer.write_all(&text(50_000, 4)).unwrap();
    writer.add_directory("empty-dir/", options).unwrap();
    writer.start_file("empty-dir/empty.txt", options).unwrap();
    let original = writer.finish().unwrap().into_inner();
    let before = format::parse(&Source::Memory(&original)).map_err(|_| ()).unwrap();
    let described: Vec<_> = before.entries.iter().filter(|e| e.descriptor_len > 0).map(|e| e.name_lossy()).collect();
    assert!(described.contains(&"empty-dir/empty.txt".to_owned()), "{described:?}");

    let (out, _) = run("stream.zip", original.clone(), &ResolvedConfig::new()).unwrap();
    assert_same(&original, &out);
    let after = format::parse(&Source::Memory(&out)).map_err(|_| ()).unwrap();
    for entry in &after.entries {
        assert_eq!(entry.descriptor_len, 0, "\"{}\" keeps a descriptor", entry.name_lossy());
        assert_eq!(entry.flags & format::FLAG_DESCRIPTOR, 0);
    }
    let empty = after.entries.iter().find(|e| e.name == b"empty-dir/empty.txt").unwrap();
    assert_eq!((empty.method, empty.compressed), (METHOD_STORED, 0), "an empty entry needs no deflate stream");
}

#[test]
fn zip64_entries_and_end_records() {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let large = SimpleFileOptions::default().compression_method(CompressionMethod::Stored).large_file(true);
    writer.start_file("big-log.txt", large).unwrap();
    writer.write_all(&text(200_000, 5)).unwrap();
    let empty = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for i in 0..65_540u32 {
        writer.start_file(format!("e/{i}"), empty).unwrap();
    }
    let original = writer.finish().unwrap().into_inner();
    let (out, _) = run("many.zip", original.clone(), &ResolvedConfig::new()).unwrap();
    assert!(out.len() < original.len());
    let archive = format::parse(&Source::Memory(&out)).map_err(|_| ()).unwrap();
    assert_eq!(archive.entries.len(), 65_541);
    let mut reread = ZipArchive::new(Cursor::new(&out)).unwrap();
    assert_eq!(reread.len(), 65_541);
    let mut data = Vec::new();
    reread.by_name("big-log.txt").unwrap().read_to_end(&mut data).unwrap();
    assert_eq!(data, text(200_000, 5));
}

#[test]
fn encrypted_entries_are_copied_raw() {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let secret = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(1))
        .with_aes_encryption(AesMode::Aes256, "hunter2");
    writer.start_file("secret.txt", secret).unwrap();
    writer.write_all(&text(40_000, 6)).unwrap();
    let plain = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    writer.start_file("public.txt", plain).unwrap();
    writer.write_all(&text(40_000, 7)).unwrap();
    let original = writer.finish().unwrap().into_inner();
    let (out, _) = run("vault.zip", original.clone(), &ResolvedConfig::new()).unwrap();
    assert!(out.len() < original.len());
    let mut archive = ZipArchive::new(Cursor::new(&out)).unwrap();
    let mut data = Vec::new();
    archive.by_name_decrypt("secret.txt", b"hunter2").unwrap().read_to_end(&mut data).unwrap();
    assert_eq!(data, text(40_000, 6));

    let before = format::parse(&Source::Memory(&original)).map_err(|_| ()).unwrap();
    let after = format::parse(&Source::Memory(&out)).map_err(|_| ()).unwrap();
    let raw = |a: &Archive, bytes: &[u8]| {
        let e = &a.entries[0];
        bytes[e.local_offset as usize..e.end() as usize].to_vec()
    };
    assert_eq!(raw(&before, &original), raw(&after, &out), "encrypted entry copied byte for byte");
}

/// A minimal writer for hand-made archives (hostile names, extended timestamps, overlaps).
struct Handmade {
    bytes: Vec<u8>,
    central: Vec<u8>,
    count: u64,
}

fn entry_for(name: &[u8], method: u16, content: &[u8], extra: &[u8]) -> (Entry, Vec<u8>) {
    let data = if method == METHOD_DEFLATE {
        let mut e = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
        e.write_all(content).unwrap();
        e.finish().unwrap()
    } else {
        content.to_vec()
    };
    let entry = Entry {
        made_by: 0x031E,
        version_needed: 20,
        flags: 0,
        method,
        time: 0x4A6B,
        date: 0x52EE,
        crc: crc32fast::hash(content),
        compressed: data.len() as u64,
        size: content.len() as u64,
        name: name.to_vec(),
        central_extra: extra.to_vec(),
        comment: b"entry comment".to_vec(),
        internal_attrs: 1,
        external_attrs: 0o100644 << 16,
        local_offset: 0,
        local_extra: extra.to_vec(),
        data_offset: 0,
        descriptor_len: 0,
    };
    (entry, data)
}

impl Handmade {
    fn new() -> Self {
        Self { bytes: Vec::new(), central: Vec::new(), count: 0 }
    }

    fn add(&mut self, name: &[u8], method: u16, content: &[u8], extra: &[u8]) -> u64 {
        let (entry, data) = entry_for(name, method, content, extra);
        let offset = self.bytes.len() as u64;
        let written = Written {
            offset,
            version_needed: 20,
            flags: 0,
            method,
            crc: entry.crc,
            compressed: entry.compressed,
            size: entry.size,
        };
        self.bytes.extend(local_header(&entry, &written).unwrap());
        self.bytes.extend(data);
        self.central.extend(central_header(&entry, &written).unwrap());
        self.count += 1;
        offset
    }

    /// A second central record pointing at an existing local entry.
    fn alias(&mut self, name: &[u8], method: u16, content: &[u8], offset: u64) {
        let (entry, _) = entry_for(name, method, content, &[]);
        let written = Written {
            offset,
            version_needed: 20,
            flags: 0,
            method,
            crc: entry.crc,
            compressed: entry.compressed,
            size: entry.size,
        };
        self.central.extend(central_header(&entry, &written).unwrap());
        self.count += 1;
    }

    fn finish(mut self) -> Vec<u8> {
        let cd_offset = self.bytes.len() as u64;
        let cd_size = self.central.len() as u64;
        self.bytes.extend(&self.central);
        write_end(&mut self.bytes, self.count, cd_offset, cd_size, b"").unwrap();
        self.bytes
    }
}

#[test]
fn extended_timestamps_and_entry_comments_survive() {
    // UT extra field: flags 1 (mtime) + 32-bit time; Info-ZIP Unix extra 0x7875.
    let extra = [0x55, 0x54, 5, 0, 1, 0x80, 0x5C, 0x6D, 0x65, 0x75, 0x78, 11, 0, 1, 4, 0xE8, 3, 0, 0, 4, 0xE8, 3, 0, 0];
    let mut zip = Handmade::new();
    zip.add(b"notes.txt", METHOD_STORED, &text(60_000, 8), &extra);
    let original = zip.finish();
    let (out, _) = run("t.zip", original.clone(), &ResolvedConfig::new()).unwrap();
    assert!(out.len() < original.len());
    let archive = format::parse(&Source::Memory(&out)).map_err(|_| ()).unwrap();
    let entry = &archive.entries[0];
    assert_eq!(entry.local_extra, extra);
    assert_eq!(entry.central_extra, extra);
    assert_eq!(entry.comment, b"entry comment");
    assert_eq!((entry.time, entry.date, entry.external_attrs), (0x4A6B, 0x52EE, 0o100644 << 16));
    assert_eq!(entry.method, METHOD_DEFLATE);
}

#[test]
fn hostile_names_are_refused() {
    for name in [&b"../evil.txt"[..], b"/etc/passwd", b"C:/Windows/x.dll", b"a/../../x", b"dir\\..\\..\\x"] {
        let mut zip = Handmade::new();
        zip.add(name, METHOD_STORED, b"payload", &[]);
        let err = run("evil.zip", zip.finish(), &ResolvedConfig::new()).unwrap_err();
        assert!(matches!(&err, CodecError::Unsupported(m) if m.contains("refusing")), "{err:?}");
    }
    let mut zip = Handmade::new();
    zip.add(b"a.txt", METHOD_STORED, b"one", &[]);
    zip.add(b"./a.txt", METHOD_STORED, b"two", &[]);
    let err = run("dup.zip", zip.finish(), &ResolvedConfig::new()).unwrap_err();
    assert!(matches!(&err, CodecError::Unsupported(m) if m.contains("more than once")), "{err:?}");
}

#[test]
fn zip_bombs_are_refused() {
    // High ratio: 80 MiB of zeros in one entry.
    let zeros = vec![0u8; 80 * MIB as usize];
    let mut zip = Handmade::new();
    zip.add(b"zeros.bin", METHOD_DEFLATE, &zeros, &[]);
    let bomb = zip.finish();
    assert!(bomb.len() < 200 * 1024);
    let err = run("bomb.zip", bomb.clone(), &ResolvedConfig::new()).unwrap_err();
    assert!(matches!(&err, CodecError::LimitExceeded(m) if m.contains("zip bomb")), "{err:?}");

    // Overlapping entries: two directory records sharing one body.
    let mut zip = Handmade::new();
    let offset = zip.add(b"same.txt", METHOD_STORED, &text(10_000, 9), &[]);
    zip.alias(b"same.txt", METHOD_STORED, &text(10_000, 9), offset);
    let err = run("overlap.zip", zip.finish(), &ResolvedConfig::new()).unwrap_err();
    assert!(matches!(&err, CodecError::LimitExceeded(m) if m.contains("overlap")), "{err:?}");

    // Nested: the inner bomb is data to the outer archive and is never expanded.
    let mut zip = Handmade::new();
    zip.add(b"inner.zip", METHOD_STORED, &bomb, &[]);
    zip.add(b"readme.txt", METHOD_STORED, &text(30_000, 10), &[]);
    let outer = zip.finish();
    let (out, _) = run("nested.zip", outer.clone(), &ResolvedConfig::new()).unwrap();
    assert_same(&outer, &out);
}

#[test]
fn corrupt_archives() {
    let original = sample_zip();
    let half = original[..original.len() / 2].to_vec();
    assert!(matches!(run("half.zip", half, &ResolvedConfig::new()), Err(CodecError::Corrupt(_))));

    let mut zip = Handmade::new();
    zip.add(b"a.txt", METHOD_DEFLATE, &text(20_000, 11), &[]);
    let mut damaged = zip.finish();
    damaged[200] ^= 0xFF;
    let err = run("bad.zip", damaged, &ResolvedConfig::new()).unwrap_err();
    assert!(matches!(&err, CodecError::Corrupt(m) if m.contains("a.txt")), "{err:?}");

    assert!(run("x.zip", b"PK\x03\x04 not really".to_vec(), &ResolvedConfig::new()).is_err());
}

#[test]
fn packages_with_signed_bytes_are_declined() {
    let mut zip = Handmade::new();
    zip.add(b"AndroidManifest.xml", METHOD_STORED, &text(20_000, 12), &[]);
    zip.add(b"classes.dex", METHOD_STORED, &text(20_000, 13), &[]);
    let apk = zip.finish();
    let kept = run("app.apk", apk, &ResolvedConfig::new()).unwrap_err();
    assert!(matches!(kept, CodecError::AlreadyOptimal(ref m) if m.contains("Android")), "{kept:?}");
}

#[test]
fn mimetype_stays_stored_first() {
    let mut zip = Handmade::new();
    zip.add(b"mimetype", METHOD_STORED, &b"application/epub+zip".repeat(8), &[]);
    zip.add(b"OEBPS/chapter.xhtml", METHOD_STORED, &text(50_000, 14), &[]);
    let original = zip.finish();
    assert_eq!(sniff(&original), 20);
    let (out, _) = run("book.zip", original, &ResolvedConfig::new()).unwrap();
    let archive = format::parse(&Source::Memory(&out)).map_err(|_| ()).unwrap();
    assert_eq!(archive.entries[0].name, b"mimetype");
    assert_eq!(archive.entries[0].method, METHOD_STORED);
    assert_eq!(archive.entries[1].method, METHOD_DEFLATE);
}

#[test]
fn sniffing() {
    assert_eq!(sniff(&sample_zip()), 200);
    let mut zip = Handmade::new();
    zip.add(b"[Content_Types].xml", METHOD_STORED, b"<Types/>", &[]);
    assert_eq!(sniff(&zip.finish()), 20);
    assert_eq!(sniff(b"PK\x05\x06\0\0"), 200);
    assert_eq!(sniff(b"\x89PNG"), 0);
}

#[test]
fn cancellation() {
    let dir = tempfile::tempdir().unwrap();
    let input = InputSource::from_bytes("a.zip", sample_zip(), dir.path());
    let err = ZipCodec.compress(&input, &ResolvedConfig::new(), &cancelled_sink()).unwrap_err();
    assert_eq!(err, CodecError::Cancelled);
}

static ROUTED: AtomicUsize = AtomicUsize::new(0);

/// Pretends to be the image codec: "recompresses" PNG entries to a fixed short payload and BMP
/// entries to incompressible noise half their size.
struct MediaHost;

fn noise(len: usize) -> Vec<u8> {
    let mut state = 0x9E37_79B9u32;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect()
}

impl lighter_plugin_sdk::host::HostServices for MediaHost {
    fn compress_embedded(
        &self,
        request: EmbeddedRequest<'_>,
        _: &dyn ProgressSink,
    ) -> Result<Option<lighter_plugin_sdk::host::EmbeddedResult>, CodecError> {
        assert!(!request.allow_format_change);
        if request.name_hint.ends_with(".bmp") {
            return Ok(Some(lighter_plugin_sdk::host::EmbeddedResult {
                data: noise(request.data.len() / 2),
                extension: "bmp".into(),
                codec_id: "bmp".into(),
                ..Default::default()
            }));
        }
        if !request.name_hint.ends_with(".png") {
            return Ok(None);
        }
        ROUTED.fetch_add(1, Ordering::SeqCst);
        Ok(Some(lighter_plugin_sdk::host::EmbeddedResult {
            data: b"smaller png".to_vec(),
            extension: "png".into(),
            codec_id: "png".into(),
            ..Default::default()
        }))
    }

    fn run_tool(
        &self,
        invocation: &lighter_plugin_sdk::host::ToolInvocation,
        sink: &dyn ProgressSink,
        on_line: Option<&(dyn Fn(&str) + Sync)>,
    ) -> Result<lighter_plugin_sdk::host::ToolOutput, CodecError> {
        lighter_plugin_sdk::host::NoHost.run_tool(invocation, sink, on_line)
    }

    fn tool_path(&self, _: &str) -> Option<std::path::PathBuf> {
        None
    }

    fn scratch_dir(&self) -> std::path::PathBuf {
        std::env::temp_dir()
    }

    fn acquire_hw_video(&self) -> lighter_plugin_sdk::host::HwVideoPermit {
        lighter_plugin_sdk::host::HwVideoPermit::unlimited()
    }
}

#[test]
fn aggressive_routes_media_but_not_in_signed_jars() {
    let _ = lighter_plugin_sdk::host::install_host(Box::new(MediaHost));
    let png = text(30_000, 15);
    let mut zip = Handmade::new();
    zip.add(b"img/photo.png", METHOD_STORED, &png, &[]);
    zip.add(b"notes.txt", METHOD_STORED, &text(30_000, 16), &[]);
    // Its routed result is smaller than the bitmap but larger than the bitmap deflated.
    zip.add(b"img/flat.bmp", METHOD_DEFLATE, &[7u8; 30_000], &[]);
    let original = zip.finish();
    let aggressive = ResolvedConfig::new().with("intensity", ParamValue::Enum(2));

    let (balanced, _) = run("a.zip", original.clone(), &ResolvedConfig::new()).unwrap();
    assert_same(&original, &balanced);

    let before = ROUTED.load(Ordering::SeqCst);
    let (out, notes) = run("a.zip", original.clone(), &aggressive).unwrap();
    assert!(ROUTED.load(Ordering::SeqCst) > before);
    let (contents, _) = read_all(&out);
    assert_eq!(contents[0].data, b"smaller png");
    assert_eq!(contents[1].data, text(30_000, 16));
    assert_eq!(contents[2].data, [7u8; 30_000], "a routed result larger than the original entry is dropped");
    assert!(notes.iter().any(|n| n.contains("1 media entry")), "{notes:?}");

    let mut jar = Handmade::new();
    jar.add(b"META-INF/MANIFEST.MF", METHOD_STORED, b"Manifest-Version: 1.0\r\n", &[]);
    jar.add(b"META-INF/CERT.SF", METHOD_STORED, b"Signature-Version: 1.0\r\n", &[]);
    jar.add(b"img/photo.png", METHOD_STORED, &png, &[]);
    let jar = jar.finish();
    let (out, notes) = run("lib.jar", jar.clone(), &aggressive).unwrap();
    assert_same(&jar, &out);
    assert!(notes.iter().any(|n| n.contains("signed JAR")));
}

#[test]
fn work_stays_within_the_thread_budget() {
    let mut zip = Handmade::new();
    for i in 0..12u32 {
        zip.add(format!("logs/{i}.txt").as_bytes(), METHOD_STORED, &text(60_000, 40 + i), &[]);
    }
    let original = zip.finish();
    for threads in [1usize, 3] {
        let sink = ThreadSink::default();
        let config = ResolvedConfig::new().with(reserved::THREADS, ParamValue::Number(threads as f64));
        let dir = tempfile::tempdir().unwrap();
        let input = InputSource::from_bytes("logs.zip", original.clone(), dir.path());
        ZipCodec.compress(&input, &config, &sink).unwrap();
        sink.assert_within(threads);
    }
}

/// A host scoped to the job (as the core scopes each engine's), recording the thread budget of
/// every embedded request.
#[derive(Default)]
struct ScopedHost(std::sync::Mutex<Vec<usize>>);

impl lighter_plugin_sdk::host::HostServices for ScopedHost {
    fn compress_embedded(
        &self,
        request: EmbeddedRequest<'_>,
        _: &dyn ProgressSink,
    ) -> Result<Option<lighter_plugin_sdk::host::EmbeddedResult>, CodecError> {
        self.0.lock().unwrap().push(request.config.thread_budget());
        Ok(None)
    }

    fn run_tool(
        &self,
        invocation: &lighter_plugin_sdk::host::ToolInvocation,
        sink: &dyn ProgressSink,
        on_line: Option<&(dyn Fn(&str) + Sync)>,
    ) -> Result<lighter_plugin_sdk::host::ToolOutput, CodecError> {
        lighter_plugin_sdk::host::NoHost.run_tool(invocation, sink, on_line)
    }

    fn tool_path(&self, _: &str) -> Option<std::path::PathBuf> {
        None
    }

    fn scratch_dir(&self) -> std::path::PathBuf {
        std::env::temp_dir()
    }

    fn acquire_hw_video(&self) -> lighter_plugin_sdk::host::HwVideoPermit {
        lighter_plugin_sdk::host::HwVideoPermit::unlimited()
    }
}

#[test]
fn media_entries_reach_the_callers_host_with_a_share_of_the_threads() {
    let mut zip = Handmade::new();
    for i in 0..4u32 {
        zip.add(format!("img/{i}.png").as_bytes(), METHOD_STORED, &text(30_000, 60 + i), &[]);
    }
    let original = zip.finish();
    let config =
        ResolvedConfig::new().with("intensity", ParamValue::Enum(2)).with(reserved::THREADS, ParamValue::Number(8.0));
    let host = std::sync::Arc::new(ScopedHost::default());
    let dir = tempfile::tempdir().unwrap();
    let input = InputSource::from_bytes("pictures.zip", original, dir.path());
    let scoped: std::sync::Arc<dyn lighter_plugin_sdk::host::HostServices> = host.clone();
    lighter_plugin_sdk::host::with_host(scoped, || ZipCodec.compress(&input, &config, &NullSink)).unwrap();
    // Four entries side by side on eight threads: two each.
    assert_eq!(*host.0.lock().unwrap(), [2, 2, 2, 2]);
}
