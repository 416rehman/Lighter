//! Damaged variants of valid samples, fed to every codec: none may panic, and every success must
//! keep the promise of never returning more bytes than it was given.
//!
//! `CODEC_MISC_MUTATIONS` raises the number of variants per sample for longer local runs.

use std::io::{Cursor, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};

use ::zip::write::SimpleFileOptions;
use ::zip::{CompressionMethod, ZipWriter};
use lighter_plugin_sdk::common::Intensity;
use lighter_plugin_sdk::{CodecPlugin, InputSource, NullSink, OutputData, ParamValue, ResolvedConfig};
use xz_native::Check;

use crate::streams::{ZstdSettings, xz_writer, zstd_encoder};

/// xorshift64*: deterministic, so a failure names a reproducible case.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

fn mutate(sample: &[u8], rng: &mut Rng) -> Vec<u8> {
    let mut data = sample.to_vec();
    for _ in 0..1 + rng.below(3) {
        if data.is_empty() {
            break;
        }
        let at = rng.below(data.len());
        match rng.below(6) {
            0 => data[at] ^= 1 << rng.below(8),
            1 => data[at] = rng.next() as u8,
            2 => {
                let value: [u8; 4] = [[0; 4], [0xFF; 4], [0x7F, 0xFF, 0xFF, 0xFF], [0x80, 0, 0, 0]][rng.below(4)];
                let end = (at + 4).min(data.len());
                data[at..end].copy_from_slice(&value[..end - at]);
            }
            3 => data.truncate(at),
            4 => {
                let len = rng.below(64).min(data.len() - at);
                let chunk = data[at..at + len].to_vec();
                let to = rng.below(data.len());
                data.splice(to..to, chunk);
            }
            _ => {
                let end = (at + 1 + rng.below(32)).min(data.len());
                data.drain(at..end);
            }
        }
    }
    data
}

fn iterations() -> usize {
    std::env::var("CODEC_MISC_MUTATIONS").ok().and_then(|v| v.parse().ok()).unwrap_or(60)
}

fn hammer(codec: &dyn CodecPlugin, name: &str, sample: &[u8], configs: &[ResolvedConfig], seed: u64) {
    let dir = tempfile::tempdir().unwrap();
    let mut rng = Rng(seed | 1);
    for round in 0..iterations() {
        let data = mutate(sample, &mut rng);
        let config = &configs[round % configs.len()];
        codec.sniff(&data[..data.len().min(lighter_plugin_sdk::SNIFF_LEN)]);
        let input = InputSource::from_bytes(name, data.clone(), dir.path());
        let result = catch_unwind(AssertUnwindSafe(|| codec.compress(&input, config, &NullSink)));
        let Ok(result) = result else {
            panic!("{} panicked on {name} variant {round} (seed {seed})", codec.id());
        };
        if let Ok(out) = result {
            let len = match &out.data {
                OutputData::Bytes(bytes) => bytes.len() as u64,
                OutputData::File(path) => std::fs::metadata(path).unwrap().len(),
            };
            assert!(len <= data.len() as u64, "{} grew {name} variant {round}: {len} > {}", codec.id(), data.len());
        }
    }
}

fn configs() -> Vec<ResolvedConfig> {
    let with = |intensity: u16, keep: bool| {
        ResolvedConfig::new()
            .with("intensity", ParamValue::Enum(intensity))
            .with("metadata", ParamValue::Enum(u16::from(keep)))
    };
    vec![ResolvedConfig::new(), with(0, true), with(2, false)]
}

fn text(len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut i = 0u32;
    while out.len() < len {
        out.extend_from_slice(format!("record {i}: lighter keeps every byte it promises\n").as_bytes());
        i = i.wrapping_mul(1_103_515_245).wrapping_add(12_345) % 997;
    }
    out.truncate(len);
    out
}

fn tarball() -> Vec<u8> {
    let mut builder = ::tar::Builder::new(Vec::new());
    for (name, data) in [
        ("docs/readme.txt".to_owned(), text(3000)),
        (format!("{}/long-name.txt", "deep".repeat(40)), text(900)),
        ("empty.txt".to_owned(), Vec::new()),
    ] {
        let mut header = ::tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        builder.append_data(&mut header, &name, &data[..]).unwrap();
    }
    builder.into_inner().unwrap()
}

#[test]
fn archives_survive_damage() {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    zip.add_directory("dir/", stored).unwrap();
    zip.start_file("dir/a.txt", deflated).unwrap();
    zip.write_all(&text(4000)).unwrap();
    zip.start_file("b.json", stored).unwrap();
    zip.write_all(&b"{\"k\": [1, 2, 3]}\n".repeat(100)).unwrap();
    zip.start_file("big.bin", stored.large_file(true)).unwrap();
    zip.write_all(&text(500)).unwrap();
    zip.set_comment("comment").unwrap();
    let zip = zip.finish().unwrap().into_inner();
    hammer(&crate::ZipCodec, "a.zip", &zip, &configs(), 1);

    let mut stream = ZipWriter::new_stream(Vec::new());
    stream.start_file("s.txt", deflated).unwrap();
    stream.write_all(&text(3000)).unwrap();
    let stream = stream.finish().unwrap().into_inner();
    hammer(&crate::ZipCodec, "s.zip", &stream, &configs(), 2);

    let mut header = vec![0x1F, 0x8B, 8, 4 | 8 | 16, 1, 2, 3, 4, 0, 3, 6, 0, b'A', b'B', 2, 0, 9, 9];
    header.extend_from_slice(b"name.txt\0a comment\0");
    let mut gz = crate::gzip::gzip_bytes(&text(5000), &header);
    gz.extend(crate::gzip::gzip_bytes(&text(700), &[0x1F, 0x8B, 8, 0, 0, 0, 0, 0, 0, 3]));
    hammer(&crate::GzipCodec, "a.txt.gz", &gz, &configs(), 3);
}

#[test]
fn tarballs_survive_damage() {
    let tar = tarball();
    let zstd = ResolvedConfig::new().with("archive", ParamValue::Enum(1));
    hammer(&crate::TarCodec, "a.tar", &tar, std::slice::from_ref(&zstd), 4);

    let tgz = crate::gzip::gzip_bytes(&tar, &[0x1F, 0x8B, 8, 0, 0, 0, 0, 0, 0, 3]);
    hammer(&crate::TarCodec, "a.tgz", &tgz, &[ResolvedConfig::new(), zstd.clone()], 5);

    let mut xz = xz_writer(Vec::new(), Intensity::Balanced, Check::Crc64, Some(tar.len() as u64)).unwrap();
    xz.write_all(&tar).unwrap();
    hammer(&crate::TarCodec, "a.tar.xz", &xz.finish().unwrap(), &[ResolvedConfig::new(), zstd], 6);

    let settings = ZstdSettings { intensity: Intensity::Balanced, exact_size: None, size_hint: None, threads: 1 };
    let mut zst = zstd_encoder(Vec::new(), settings).unwrap();
    zst.write_all(&tar).unwrap();
    hammer(&crate::TarCodec, "a.tar.zst", &zst.finish().unwrap(), &configs(), 7);
}

#[test]
fn text_formats_survive_damage() {
    let json =
        br#"{"name": "lighter", "list": [1, -2.5e+3, true, false, null, "\u00e9\n"], "nested": {"a": [[], {}]}}"#;
    hammer(&crate::JsonCodec, "a.json", json, &configs(), 8);
    let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<?xml-stylesheet href="s.css"?>
<!DOCTYPE root [ <!ELEMENT p (#PCDATA|b)*> <!ATTLIST pre xml:space (preserve) #FIXED "preserve"> ]>
<!-- comment -->
<root xmlns:x="urn:x" a='1'>
  <p>mixed <b>bold</b> text &amp; &#x41; </p>
  <pre>  keep   this  </pre>
  <x:item  x:attr="v"  ></x:item>
  <![CDATA[ raw <data> ]]>
  <?php echo 1; ?>
</root>
"#;
    hammer(&crate::XmlCodec, "a.xml", xml, &configs(), 9);
}

#[test]
fn binaries_survive_damage() {
    let ttf = crate::font::tests::ttf();
    hammer(&crate::FontCodec, "a.ttf", &ttf, &configs(), 10);
    let woff = crate::font::tests::stored_woff(&crate::font::tests::test_font(0), Some(b"<metadata/>"));
    hammer(&crate::FontCodec, "a.woff", &woff, &configs(), 11);
    let woff2 = woofwoof::compress(&ttf, "", 5, true).unwrap();
    hammer(&crate::FontCodec, "a.woff2", &woff2, &configs(), 12);
    hammer(&crate::WasmCodec, "a.wasm", &crate::wasm::tests::debug_heavy(), &configs(), 13);
}
