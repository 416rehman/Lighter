use std::io::Write;

use lighter_plugin_sdk::{NullSink, OutputData, ParamValue};

use super::glyf::Point;
use super::sfnt::{Table, be32};
use super::*;
use crate::common::testing::cancelled_sink;

fn polygon(x0: i32, count: usize, radius: i32, overlap: bool) -> Glyph {
    let points: Vec<Point> = (0..count)
        .map(|i| {
            let angle = i as f64 / count as f64 * std::f64::consts::TAU;
            let x = x0 + radius + (f64::from(radius) * angle.cos()).round() as i32;
            let y = radius + (f64::from(radius) * angle.sin()).round() as i32;
            Point { x, y, on_curve: i % 3 != 1 }
        })
        .collect();
    let bbox = [
        points.iter().map(|p| p.x).min().unwrap() as i16,
        points.iter().map(|p| p.y).min().unwrap() as i16,
        points.iter().map(|p| p.x).max().unwrap() as i16,
        points.iter().map(|p| p.y).max().unwrap() as i16,
    ];
    let half = count as u16 / 2;
    Glyph::Simple {
        bbox,
        end_points: vec![half - 1, count as u16 - 1],
        instructions: vec![0x40, 1, 2],
        points,
        overlap,
    }
}

fn composite() -> Glyph {
    let mut components = Vec::new();
    components.extend_from_slice(&(0x0020u16 | 0x0002).to_be_bytes());
    components.extend_from_slice(&[0, 1, 10, 20]);
    components.extend_from_slice(&0x0002u16.to_be_bytes());
    components.extend_from_slice(&[0, 2, 0, 0]);
    Glyph::Composite { bbox: [10, 0, 1300, 900], components, instructions: None }
}

fn outlines() -> Vec<Glyph> {
    let mut glyphs = vec![Glyph::Empty, polygon(10, 24, 240, false), polygon(40, 60, 420, true), composite()];
    for i in 0..12 {
        glyphs.push(polygon(i * 7, 16 + i as usize * 4, 200 + i * 30, false));
    }
    glyphs
}

/// glyf written the way a careless tool would: no repeats, every coordinate as a word.
fn loose(glyph: &Glyph) -> Vec<u8> {
    let mut out = Vec::new();
    match glyph {
        Glyph::Empty => {}
        Glyph::Simple { bbox, end_points, instructions, points, overlap } => {
            out.extend_from_slice(&(end_points.len() as i16).to_be_bytes());
            bbox.iter().for_each(|v| out.extend_from_slice(&v.to_be_bytes()));
            end_points.iter().for_each(|v| out.extend_from_slice(&v.to_be_bytes()));
            out.extend_from_slice(&(instructions.len() as u16).to_be_bytes());
            out.extend_from_slice(instructions);
            for (i, p) in points.iter().enumerate() {
                out.push(u8::from(p.on_curve) | if i == 0 && *overlap { 0x40 } else { 0 });
            }
            let mut last = 0;
            for p in points {
                out.extend_from_slice(&((p.x - last) as i16).to_be_bytes());
                last = p.x;
            }
            last = 0;
            for p in points {
                out.extend_from_slice(&((p.y - last) as i16).to_be_bytes());
                last = p.y;
            }
        }
        Glyph::Composite { bbox, components, .. } => {
            out.extend_from_slice(&(-1i16).to_be_bytes());
            bbox.iter().for_each(|v| out.extend_from_slice(&v.to_be_bytes()));
            out.extend_from_slice(components);
        }
    }
    out
}

fn table(tag: &[u8; 4], data: Vec<u8>) -> Table {
    Table { tag: *tag, data }
}

pub(crate) fn test_font(signatures: u16) -> Font {
    let glyphs = outlines();
    let mut glyf = Vec::new();
    let mut loca = Vec::new();
    for glyph in &glyphs {
        loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());
        glyf.extend_from_slice(&loose(glyph));
        glyf.resize(glyf.len().div_ceil(4) * 4, 0);
    }
    loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());
    let n = glyphs.len() as u16;

    let mut head = vec![0u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    head[4..8].copy_from_slice(&0x0001_8000u32.to_be_bytes());
    head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000u16.to_be_bytes());
    head[50..52].copy_from_slice(&1u16.to_be_bytes());
    let mut hhea = vec![0u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hhea[4..6].copy_from_slice(&800i16.to_be_bytes());
    hhea[34..36].copy_from_slice(&n.to_be_bytes());
    let mut maxp = vec![0u8; 32];
    maxp[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    maxp[4..6].copy_from_slice(&n.to_be_bytes());
    let mut hmtx = Vec::new();
    for (i, glyph) in glyphs.iter().enumerate() {
        let advance: u16 = [500, 600, 900][i.min(2)];
        hmtx.extend_from_slice(&advance.to_be_bytes());
        hmtx.extend_from_slice(&glyph.x_min().to_be_bytes());
    }
    let mut post = vec![0u8; 32];
    post[0..4].copy_from_slice(&0x0003_0000u32.to_be_bytes());
    let name = b"Lighter Test Sans Regular Version 1.000 Lighter Test Sans ".repeat(4);
    let mut dsig = vec![0, 0, 0, 1, 0, 0, 0, 0];
    dsig[4..6].copy_from_slice(&signatures.to_be_bytes());

    Font {
        flavor: sfnt::TRUETYPE,
        tables: vec![
            table(b"head", head),
            table(b"hhea", hhea),
            table(b"maxp", maxp),
            table(b"OS/2", vec![0; 78]),
            table(b"hmtx", hmtx),
            table(b"cmap", vec![0, 0, 0, 0]),
            table(b"loca", loca),
            table(b"glyf", glyf),
            table(b"name", name),
            table(b"post", post),
            table(b"FFTM", vec![0, 0, 0, 1, 1, 2, 3, 4, 5, 6, 7, 8]),
            table(b"DSIG", dsig),
        ],
    }
}

pub(crate) fn ttf() -> Vec<u8> {
    sfnt::build(&test_font(0))
}

fn config(format: u16, intensity: u16, keep_metadata: bool) -> ResolvedConfig {
    ResolvedConfig::new()
        .with("format", ParamValue::Enum(format))
        .with("intensity", ParamValue::Enum(intensity))
        .with("metadata", ParamValue::Enum(u16::from(keep_metadata)))
}

fn run(name: &str, data: Vec<u8>, config: &ResolvedConfig) -> Result<(Vec<u8>, OutputMeta), CodecError> {
    let dir = tempfile::tempdir().unwrap();
    let input = InputSource::from_bytes(name, data, dir.path());
    let out = FontCodec.compress(&input, config, &NullSink)?;
    let bytes = match &out.data {
        OutputData::Bytes(b) => b.clone(),
        OutputData::File(p) => std::fs::read(p).unwrap(),
    };
    Ok((bytes, out))
}

fn without_editor_tables(mut font: Font) -> Font {
    font.tables.retain(|t| !EDITOR_TABLES.contains(&&t.tag));
    font
}

/// Stored (uncompressed) WOFF tables with a zlib metadata block, as old tools wrote them.
pub(crate) fn stored_woff(font: &Font, metadata: Option<&[u8]>) -> Vec<u8> {
    let mut tables = font.tables.clone();
    tables.sort_by_key(|t| t.tag);
    let mut out = vec![0u8; 44 + 20 * tables.len()];
    for (i, t) in tables.iter().enumerate() {
        let offset = out.len() as u32;
        out.extend_from_slice(&t.data);
        out.resize(out.len().div_ceil(4) * 4, 0);
        let at = 44 + 20 * i;
        out[at..at + 4].copy_from_slice(&t.tag);
        out[at + 4..at + 8].copy_from_slice(&offset.to_be_bytes());
        out[at + 8..at + 12].copy_from_slice(&(t.data.len() as u32).to_be_bytes());
        out[at + 12..at + 16].copy_from_slice(&(t.data.len() as u32).to_be_bytes());
        out[at + 16..at + 20].copy_from_slice(&sfnt::table_checksum(&t.tag, &t.data).to_be_bytes());
    }
    if let Some(xml) = metadata {
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        z.write_all(xml).unwrap();
        let packed = z.finish().unwrap();
        let offset = out.len() as u32;
        out[24..28].copy_from_slice(&offset.to_be_bytes());
        out[28..32].copy_from_slice(&(packed.len() as u32).to_be_bytes());
        out[32..36].copy_from_slice(&(xml.len() as u32).to_be_bytes());
        out.extend_from_slice(&packed);
    }
    let len = out.len() as u32;
    out[0..4].copy_from_slice(b"wOFF");
    out[4..8].copy_from_slice(&font.flavor.to_be_bytes());
    out[8..12].copy_from_slice(&len.to_be_bytes());
    out[12..14].copy_from_slice(&(tables.len() as u16).to_be_bytes());
    out[16..20].copy_from_slice(&(sfnt::sfnt_size(tables.iter().map(|t| t.data.len())) as u32).to_be_bytes());
    out[20..22].copy_from_slice(&1u16.to_be_bytes());
    out
}

#[test]
fn sniffing() {
    let font = ttf();
    assert_eq!(sniff(&font), 200);
    assert_eq!(sniff(b"wOF2\0\0"), 220);
    assert_eq!(sniff(b"wOFF\0\0"), 220);
    assert_eq!(sniff(b"OTTO\0\x01"), 200);
    let mut wrong = font.clone();
    wrong[6..8].copy_from_slice(&999u16.to_be_bytes());
    assert_eq!(sniff(&wrong), 0, "searchRange must match the table count");
    assert_eq!(sniff(b"ttcf\0\x01\0\0"), 0);
    assert_eq!(sniff(b"PK\x03\x04"), 0);
}

#[test]
fn ttf_cleanup_keeps_outlines_and_metrics() {
    let original = test_font(0);
    let data = sfnt::build(&original);
    let (bytes, meta) = run("a.ttf", data.clone(), &ResolvedConfig::new()).unwrap();
    assert_eq!(meta.extension, "ttf");
    assert!(bytes.len() < data.len() * 3 / 4, "{} vs {}", bytes.len(), data.len());
    let notes = meta.notes.join(" ");
    for expected in ["re-encoded outlines", "compacted metrics", "removed editor tables"] {
        assert!(notes.contains(expected), "{notes}");
    }
    let font = sfnt::parse(&bytes).unwrap();
    assert_eq!(glyphs(&font), Some(outlines()));
    assert_eq!(metrics(&font), metrics(&original));
    assert_eq!(be16(font.table(b"hhea").unwrap(), 34), Some(3));
    assert_eq!(long_loca(&font), Some(false));
    assert!(font.table(b"FFTM").is_none());
    assert_eq!(font.table(b"DSIG"), original.table(b"DSIG"), "an unsigned DSIG stub is kept");
    assert_eq!(sfnt::checksum(&bytes), 0xB1B0_AFBA);
    equivalent(&without_editor_tables(original), &font).unwrap();

    let again = run("a.ttf", bytes, &ResolvedConfig::new()).unwrap_err();
    assert!(matches!(again, CodecError::AlreadyOptimal(ref m) if m.contains("already")), "{again:?}");
}

#[test]
fn lossless_keeps_every_table_byte() {
    let original = test_font(0);
    let data = sfnt::build(&original);
    let same = run("a.ttf", data.clone(), &config(0, 0, true)).unwrap_err();
    assert!(matches!(same, CodecError::AlreadyOptimal(ref m) if m.contains("already")), "{same:?}");

    let (bytes, _) = run("a.ttf", data, &config(0, 0, false)).unwrap();
    let font = sfnt::parse(&bytes).unwrap();
    let expected = without_editor_tables(original);
    for t in &expected.tables {
        if &t.tag != b"head" {
            assert_eq!(font.table(&t.tag), Some(t.data.as_slice()));
        }
    }
    assert_eq!(font.tables.len(), expected.tables.len());
}

#[test]
fn ttf_to_woff2_is_readable_by_the_reference_decoder() {
    let original = without_editor_tables(test_font(0));
    let (bytes, meta) = run("a.ttf", ttf(), &config(2, 1, false)).unwrap();
    assert_eq!(meta.extension, "woff2");
    assert!(meta.notes.join(" ").contains("converted to WOFF2"));
    let ours = woff2::decode(&bytes).unwrap();
    equivalent(&original, &ours.font).unwrap();

    let reference = woofwoof::decompress(&bytes).expect("reference decoder accepts our WOFF2");
    let theirs = sfnt::parse(&reference).unwrap();
    equivalent(&original, &theirs).unwrap();
    assert_eq!(glyphs(&theirs), Some(outlines()));

    let (lossless, _) = run("a.ttf", ttf(), &config(2, 0, false)).unwrap();
    let decoded = woff2::decode(&lossless).unwrap();
    for t in &original.tables {
        if &t.tag != b"head" {
            assert_eq!(decoded.font.table(&t.tag), Some(t.data.as_slice()), "{:?}", t.tag);
        }
    }
    let reference = sfnt::parse(&woofwoof::decompress(&lossless).unwrap()).unwrap();
    assert_eq!(reference.table(b"glyf"), original.table(b"glyf"));
}

#[test]
fn reference_woff2_decodes_and_recompresses() {
    let source = ttf();
    let weak = woofwoof::compress(&source, "", 2, true).unwrap();
    let decoded = woff2::decode(&weak).unwrap();
    // The reference encoder drops DSIG; everything else must match the source font.
    let mut expected = test_font(0);
    expected.tables.retain(|t| &t.tag != b"DSIG");
    equivalent(&expected, &decoded.font).unwrap();

    let (bytes, meta) = run("a.woff2", weak.clone(), &config(0, 1, true)).unwrap();
    assert_eq!(meta.extension, "woff2");
    assert!(bytes.len() < weak.len());
    equivalent(&decoded.font, &woff2::decode(&bytes).unwrap().font).unwrap();
    assert!(woofwoof::decompress(&bytes).is_some());

    let untransformed = woofwoof::compress(&source, "", 2, false).unwrap();
    let (bytes, _) = run("b.woff2", untransformed.clone(), &config(0, 2, false)).unwrap();
    assert!(bytes.len() < untransformed.len());
    let again = woff2::decode(&bytes).unwrap();
    assert!(again.font.table(b"FFTM").is_none());
    assert_eq!(glyphs(&again.font), Some(outlines()));
}

#[test]
fn woff2_metadata_follows_the_metadata_policy() {
    let xml = "<?xml version=\"1.0\"?><metadata version=\"1.0\"><license text=\"OFL\"/></metadata>";
    let source = woofwoof::compress(&ttf(), xml, 5, true).unwrap();
    let (kept, _) = run("a.woff2", source.clone(), &config(0, 1, true)).unwrap();
    assert_eq!(woff2::decode(&kept).unwrap().extras.metadata.as_deref(), Some(xml.as_bytes()));
    let (stripped, meta) = run("a.woff2", source, &config(0, 1, false)).unwrap();
    assert_eq!(woff2::decode(&stripped).unwrap().extras.metadata, None);
    assert!(meta.notes.join(" ").contains("removed WOFF metadata"));
}

#[test]
fn woff_converts_or_recompresses() {
    let font = test_font(0);
    let xml = b"<metadata version=\"1.0\"><vendor name=\"Lighter\"/></metadata>";
    let source = stored_woff(&font, Some(xml));

    let (woff2_bytes, meta) = run("a.woff", source.clone(), &ResolvedConfig::new()).unwrap();
    assert_eq!(meta.extension, "woff2");
    assert!(meta.notes.join(" ").contains("converted WOFF to WOFF2"));
    equivalent(&without_editor_tables(font.clone()), &woff2::decode(&woff2_bytes).unwrap().font).unwrap();

    let (woff_bytes, meta) = run("a.woff", source.clone(), &config(1, 0, true)).unwrap();
    assert_eq!(meta.extension, "woff");
    assert!(woff_bytes.len() < source.len() / 2);
    let (decoded, extras) = woff::decode(&woff_bytes).unwrap();
    let (original, original_extras) = woff::decode(&source).unwrap();
    assert_eq!(decoded.tables.len(), original.tables.len());
    for t in &original.tables {
        assert_eq!(decoded.table(&t.tag), Some(t.data.as_slice()));
    }
    assert_eq!(extras, original_extras);
    assert_eq!(extras.metadata.as_deref(), Some(&xml[..]));
}

#[test]
fn explicit_web_and_desktop_containers_round_trip_even_when_larger() {
    let input = ttf();
    let (web, meta) = run("sample.ttf", input.clone(), &config(3, 0, true)).unwrap();
    assert_eq!(meta.extension, "woff");
    assert!(meta.transformed);
    let (desktop, meta) = run("sample.woff", web.clone(), &config(4, 0, true)).unwrap();
    assert_eq!(meta.extension, "ttf");
    assert!(meta.transformed && desktop.len() > web.len());
    equivalent(&sfnt::parse(&input).unwrap(), &sfnt::parse(&desktop).unwrap()).unwrap();
}

#[test]
fn signed_fonts_keep_their_signed_bytes() {
    let signed = test_font(1);
    let data = sfnt::build(&signed);
    for format in [0, 1] {
        let kept = run("signed.ttf", data.clone(), &config(format, 2, false)).unwrap_err();
        assert!(matches!(kept, CodecError::AlreadyOptimal(ref m) if m.contains("signature")), "{kept:?}");
    }

    // WOFF repacking keeps every table byte, editor tables and DSIG included.
    let woff = stored_woff(&signed, None);
    let (bytes, meta) = run("signed.woff", woff.clone(), &config(1, 2, false)).unwrap();
    assert_eq!(meta.extension, "woff");
    assert!(bytes.len() < woff.len());
    let (repacked, _) = woff::decode(&bytes).unwrap();
    assert_eq!(repacked, woff::decode(&woff).unwrap().0);

    // WOFF2 cannot keep the signed bytes, so the signature goes, as the reference encoder does.
    let (bytes, meta) = run("signed.ttf", data, &config(2, 2, false)).unwrap();
    assert_eq!(meta.extension, "woff2");
    assert!(meta.notes.join(" ").contains("removed the digital signature"), "{:?}", meta.notes);
    let decoded = woff2::decode(&bytes).unwrap().font;
    assert!(decoded.table(b"DSIG").is_none());
    assert_eq!(glyphs(&decoded), Some(outlines()));
    let (_, meta) = run("signed.woff", woff, &ResolvedConfig::new()).unwrap();
    assert_eq!(meta.extension, "woff2");
}

#[test]
fn corrupt_and_unsupported_inputs() {
    let woff2 = woofwoof::compress(&ttf(), "", 5, true).unwrap();
    let corrupt_cases: Vec<(&str, Vec<u8>)> = vec![
        ("a.woff2", woff2[..woff2.len() - 9].to_vec()),
        ("b.woff2", {
            let mut d = woff2.clone();
            let at = d.len() - 40;
            d[at] ^= 0x5A;
            d[at + 1] ^= 0xA5;
            d
        }),
        ("c.ttf", b"not a font at all, just text".to_vec()),
        ("d.ttf", {
            let mut d = ttf();
            d[12 + 12..12 + 16].copy_from_slice(&u32::MAX.to_be_bytes());
            d
        }),
        ("e.woff", {
            let mut d = stored_woff(&test_font(0), None);
            d.truncate(d.len() - 4);
            d
        }),
    ];
    for (name, data) in corrupt_cases {
        let err = run(name, data, &ResolvedConfig::new()).unwrap_err();
        assert!(matches!(err, CodecError::Corrupt(_)), "{name}: {err:?}");
    }
    let mut collection = b"ttcf\0\x01\0\0\0\0\0\x01".to_vec();
    collection.extend_from_slice(&[0; 32]);
    assert!(matches!(run("f.ttc", collection, &ResolvedConfig::new()), Err(CodecError::Unsupported(_))));

    let mut huge_glyphs = woff2.clone();
    let header_end = 48;
    assert_eq!(be32(&huge_glyphs, 0), Some(u32::from_be_bytes(*b"wOF2")));
    huge_glyphs.truncate(header_end);
    assert!(woff2::decode(&huge_glyphs).is_err());
}

#[test]
fn cancellation() {
    let dir = tempfile::tempdir().unwrap();
    let input = InputSource::from_bytes("a.ttf", ttf(), dir.path());
    let err = FontCodec.compress(&input, &config(2, 1, false), &cancelled_sink()).unwrap_err();
    assert_eq!(err, CodecError::Cancelled);
}
