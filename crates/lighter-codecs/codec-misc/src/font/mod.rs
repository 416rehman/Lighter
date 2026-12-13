//! Fonts: lossless TrueType/OpenType cleanup, WOFF recompression and WOFF/WOFF2 conversion.
//!
//! Every output is decoded again and compared with the source table by table: byte-equal,
//! except where WOFF2 or the cleanup re-encode a table without changing its meaning (outlines,
//! metrics, the checksum adjustment), which are compared semantically.

mod glyf;
mod sfnt;
mod woff;
mod woff2;

use lighter_plugin_sdk::common::{Intensity, MetadataMode};
use lighter_plugin_sdk::{
    CodecError, CodecPlugin, InputSource, OutputMeta, ParamDef, ParamKind, ProgressSink, ResolvedConfig,
};

use crate::common::{already_optimal, check_cancelled, corrupt, read_input};
use crate::deflate::Effort;
use glyf::Glyph;
use sfnt::{Font, Tag, be16};
use woff::Extras;

/// Font output format.
pub const FORMAT: ParamDef =
    ParamDef::new("format", "FORMAT", ParamKind::Enum { options: &["Auto", "Keep", "WOFF2", "WOFF", "Desktop"], default_idx: 0 })
        .with_help("Auto converts WOFF to WOFF2. Desktop unwraps web fonts as TTF or OTF according to their outlines. Web metadata is omitted from desktop files.");

const SCHEMA: &[ParamDef] = &[FORMAT];

/// Editor bookkeeping that no renderer reads (FontForge timestamps and private data).
const EDITOR_TABLES: [&Tag; 2] = [b"FFTM", b"PfEd"];

#[derive(Debug, Default)]
pub struct FontCodec;

impl CodecPlugin for FontCodec {
    fn id(&self) -> &'static str {
        "font"
    }

    fn group_id(&self) -> &'static str {
        lighter_plugin_sdk::groups::MISC
    }

    fn display_name(&self) -> &'static str {
        "FONT"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["ttf", "otf", "woff", "woff2"]
    }

    fn sniff(&self, header: &[u8]) -> u8 {
        sniff(header)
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
        crate::common::within_thread_budget(config, || compress(input, config, sink))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Container {
    Sfnt,
    Woff,
    Woff2,
}

fn container(header: &[u8]) -> Option<Container> {
    match header.get(..4)? {
        b"wOF2" => Some(Container::Woff2),
        b"wOFF" => Some(Container::Woff),
        [0, 1, 0, 0] | b"OTTO" | b"true" | b"ttcf" => Some(Container::Sfnt),
        _ => None,
    }
}

/// An SFNT directory whose binary-search fields agree with its table count.
fn plausible_directory(header: &[u8]) -> bool {
    let Some(count) = be16(header, 4).filter(|&n| (1..=1024).contains(&n)) else { return false };
    let selector = 15 - count.leading_zeros() as u16;
    let tag_ok = header.get(12..16).is_none_or(|tag| tag.iter().all(|b| (0x20..0x7F).contains(b)));
    be16(header, 6) == Some(16 << selector) && be16(header, 8) == Some(selector) && tag_ok
}

fn sniff(header: &[u8]) -> u8 {
    match header.get(..4) {
        Some(b"wOF2" | b"wOFF") => 220,
        Some(b"OTTO") => 200,
        Some([0, 1, 0, 0]) if plausible_directory(header) => 200,
        Some(b"true") if plausible_directory(header) => 180,
        _ => 0,
    }
}

fn mismatch(what: &str) -> CodecError {
    CodecError::Other(format!("font verification failed: {what} changed meaning; the original is kept"))
}

/// Glyph count, from maxp.
fn num_glyphs(font: &Font) -> Option<usize> {
    be16(font.table(b"maxp")?, 4).map(usize::from)
}

fn long_loca(font: &Font) -> Option<bool> {
    match be16(font.table(b"head")?, 50)? {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

fn glyphs(font: &Font) -> Option<Vec<Glyph>> {
    glyf::parse_glyphs(font.table(b"glyf")?, font.table(b"loca")?, num_glyphs(font)?, long_loca(font)?).ok()
}

/// (advance, left side bearing) per glyph.
fn metrics(font: &Font) -> Option<Vec<(u16, i16)>> {
    let hmtx = font.table(b"hmtx")?;
    let hmetrics = usize::from(be16(font.table(b"hhea")?, 34)?);
    let glyphs = num_glyphs(font)?;
    if hmetrics == 0 || hmetrics > glyphs || hmtx.len() < 4 * hmetrics + 2 * (glyphs - hmetrics) {
        return None;
    }
    let mut out = Vec::with_capacity(glyphs);
    for i in 0..glyphs {
        let advance = be16(hmtx, 4 * i.min(hmetrics - 1))?;
        let lsb = if i < hmetrics { be16(hmtx, 4 * i + 2)? } else { be16(hmtx, 4 * hmetrics + 2 * (i - hmetrics))? };
        out.push((advance, lsb as i16));
    }
    Some(out)
}

fn signed(font: &Font) -> bool {
    font.table(b"DSIG").and_then(|dsig| be16(dsig, 4)).is_some_and(|signatures| signatures > 0)
}

/// Byte equality outside the half-open `(start, end)` spans.
fn equal_except(a: &[u8], b: &[u8], spans: &[(usize, usize)]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).enumerate().all(|(i, (x, y))| x == y || spans.iter().any(|&(s, e)| (s..e).contains(&i)))
}

/// head equality ignoring the checksum adjustment, the loca format and the
/// "transformed losslessly" flag, which re-encoding legitimately changes.
fn heads_equal(a: &[u8], b: &[u8]) -> bool {
    let normalize = |head: &[u8]| {
        let mut head = head.to_vec();
        if let Some(flags) = head.get_mut(16) {
            *flags &= !(sfnt::LOSSLESS_TRANSFORM_FLAG >> 8) as u8;
        }
        head
    };
    equal_except(&normalize(a), &normalize(b), &[(8, 12), (50, 52)])
}

/// Same fonts, table by table, as renderers see them.
fn equivalent(a: &Font, b: &Font) -> Result<(), CodecError> {
    if a.flavor != b.flavor || a.tables.len() != b.tables.len() {
        return Err(mismatch("the table set"));
    }
    let outlines = glyphs(a);
    let outlines_same = outlines.is_some() && outlines == glyphs(b);
    let heads_same = match (a.table(b"head"), b.table(b"head")) {
        (Some(x), Some(y)) => heads_equal(x, y) && x.get(50..52) == y.get(50..52),
        (x, y) => x == y,
    };
    for table in &a.tables {
        let other = b.table(&table.tag).ok_or_else(|| mismatch("the table set"))?;
        let same = match &table.tag {
            b"glyf" | b"loca" => outlines_same || (table.data == other && heads_same),
            b"hmtx" => table.data == other || metrics(a).is_some_and(|m| Some(m) == metrics(b)),
            b"hhea" => equal_except(&table.data, other, &[(34, 36)]),
            b"head" => heads_equal(&table.data, other),
            _ => table.data == other,
        };
        if !same {
            return Err(mismatch(&format!("table '{}'", String::from_utf8_lossy(&table.tag))));
        }
    }
    Ok(())
}

/// Drops trailing repeated advance widths (they are implied by the last long metric).
fn compact_hmtx(font: &mut Font) -> bool {
    let Some(metrics) = metrics(font) else { return false };
    let hmetrics = font.table(b"hhea").and_then(|h| be16(h, 34)).map_or(0, usize::from);
    if font.table(b"hmtx").map(<[u8]>::len) != Some(4 * hmetrics + 2 * (metrics.len() - hmetrics)) {
        return false;
    }
    let last = metrics[hmetrics - 1].0;
    let needed = metrics[..hmetrics].iter().rposition(|m| m.0 != last).map_or(1, |i| i + 2);
    if needed >= hmetrics {
        return false;
    }
    let mut hmtx = Vec::with_capacity(4 * needed + 2 * (metrics.len() - needed));
    for (i, (advance, lsb)) in metrics.iter().enumerate() {
        if i < needed {
            hmtx.extend_from_slice(&advance.to_be_bytes());
        }
        hmtx.extend_from_slice(&lsb.to_be_bytes());
    }
    if let Some(field) = font.table_mut(b"hhea").and_then(|hhea| hhea.get_mut(34..36)) {
        field.copy_from_slice(&(needed as u16).to_be_bytes());
    }
    if let Some(table) = font.table_mut(b"hmtx") {
        *table = hmtx;
    }
    true
}

/// Re-encodes outlines with the smallest flag and coordinate forms and short loca offsets.
fn recompile_glyf(font: &mut Font) -> bool {
    let Some(outlines) = glyphs(font) else { return false };
    let Ok((glyf, loca, long)) = glyf::compile(&outlines) else { return false };
    let before = font.table(b"glyf").map_or(0, <[u8]>::len) + font.table(b"loca").map_or(0, <[u8]>::len);
    if glyf.len() + loca.len() >= before {
        return false;
    }
    if let Some(field) = font.table_mut(b"head").and_then(|head| head.get_mut(50..52)) {
        field.copy_from_slice(&u16::from(long).to_be_bytes());
    }
    for (tag, bytes) in [(b"glyf", glyf), (b"loca", loca)] {
        if let Some(table) = font.table_mut(tag) {
            *table = bytes;
        }
    }
    true
}

fn input_extension(input: &InputSource, font: &Font) -> String {
    match input.extension().as_str() {
        ext @ ("ttf" | "otf") => ext.to_owned(),
        _ if font.flavor == sfnt::OPENTYPE_CFF => "otf".to_owned(),
        _ => "ttf".to_owned(),
    }
}

fn compress(input: &InputSource, config: &ResolvedConfig, sink: &dyn ProgressSink) -> Result<OutputMeta, CodecError> {
    let data = read_input(input, sfnt::MAX_FONT as u64, "font")?;
    let kind = container(&data).ok_or_else(|| corrupt("not a TrueType, OpenType, WOFF or WOFF2 font"))?;
    let intensity = config.intensity();
    let strip = config.metadata() == MetadataMode::Strip;
    sink.progress(2);

    let (mut font, extras, decoded) = match kind {
        Container::Sfnt => (sfnt::parse(&data)?, Extras { version: [1, 0], ..Extras::default() }, None),
        Container::Woff => {
            let (font, extras) = woff::decode(&data)?;
            (font, extras, None)
        }
        Container::Woff2 => {
            let decoded = woff2::decode(&data)?;
            (decoded.font.clone(), decoded.extras.clone(), Some(decoded))
        }
    };
    let choice = config.enum_index(&FORMAT);
    let to_woff2 = match (kind, choice) {
        (_, 3 | 4) => false,
        (Container::Woff2, _) => true,
        (Container::Woff, 1) => false,
        (Container::Woff, _) => true,
        (Container::Sfnt, format) => format == 2,
    };
    // A signature covers the table bytes. WOFF keeps them as they are, so a signed WOFF is only
    // repacked; WOFF2 cannot keep them, so the signature goes, as the reference encoder does.
    let signature = signed(&font);
    let to_woff = choice == 3 || (choice == 1 && kind == Container::Woff);
    let converting = match choice {
        2 => kind != Container::Woff2,
        3 => kind != Container::Woff,
        4 => kind != Container::Sfnt,
        _ => false,
    };
    if signature && kind == Container::Sfnt && !to_woff2 && !to_woff {
        return Err(already_optimal("digitally signed font (DSIG) left unchanged so its signature stays valid"));
    }
    let keep_tables = signature && !to_woff2;
    check_cancelled(sink)?;
    sink.progress(8);

    let mut notes = Vec::new();
    let extras = if strip && !extras.is_empty() {
        notes.push("removed WOFF metadata");
        extras.stripped()
    } else {
        extras
    };
    let mut tables_removed = false;
    if strip && !keep_tables {
        let before = font.tables.len();
        font.tables.retain(|t| !EDITOR_TABLES.contains(&&t.tag));
        tables_removed = font.tables.len() != before;
        if tables_removed {
            notes.push("removed editor tables");
        }
    }
    if signature && to_woff2 {
        font.tables.retain(|t| &t.tag != b"DSIG");
        tables_removed = true;
        notes.push("removed the digital signature (DSIG), which WOFF2 cannot keep valid");
    }
    let reference = font.clone();
    let mut cleanup = Vec::new();
    if intensity != Intensity::Lossless && !keep_tables {
        if compact_hmtx(&mut font) {
            cleanup.push("compacted metrics");
        }
        if recompile_glyf(&mut font) {
            cleanup.push("re-encoded outlines");
        }
        if !cleanup.is_empty() {
            sfnt::mark_transformed(&mut font);
        }
    }

    let (bytes, extension) = if to_woff2 {
        let mut best = woff2::encode(&font, &extras, intensity != Intensity::Lossless, sink)?;
        match &decoded {
            // The original stream still holds the tables that Strip removes.
            Some(decoded) if !tables_removed => {
                let recompressed = woff2::recompress(decoded, &extras, sink)?;
                if recompressed.len() <= best.len() {
                    let again = woff2::decode(&recompressed)?;
                    if woff2::stream(&again) != woff2::stream(decoded) {
                        return Err(mismatch("the WOFF2 table stream"));
                    }
                    best = recompressed;
                    cleanup.clear();
                }
            }
            Some(_) => {}
            None => notes.push(if kind == Container::Woff { "converted WOFF to WOFF2" } else { "converted to WOFF2" }),
        }
        sink.progress(90);
        let again = woff2::decode(&best)?;
        equivalent(&reference, &again.font)?;
        if again.extras != extras {
            return Err(mismatch("the WOFF2 metadata"));
        }
        (best, "woff2".to_owned())
    } else if to_woff {
        let bytes = woff::encode(&font, &extras, Effort::new(intensity, data.len() as u64), sink)?;
        let (again, again_extras) = woff::decode(&bytes)?;
        if again != font || again_extras != extras {
            return Err(mismatch("a WOFF table"));
        }
        equivalent(&reference, &again)?;
        (bytes, "woff".to_owned())
    } else {
        let bytes = sfnt::build(&font);
        equivalent(&reference, &sfnt::parse(&bytes)?)?;
        (bytes, input_extension(input, &font))
    };
    sink.progress(98);

    if !converting && bytes.len() >= data.len() {
        return Err(already_optimal("already optimally packed"));
    }
    notes.extend(cleanup);
    let mut meta = OutputMeta::bytes(bytes, extension);
    meta.transformed = converting;
    if !notes.is_empty() {
        meta = meta.with_note(notes.join(", "));
    }
    Ok(meta)
}

#[cfg(test)]
pub(crate) mod tests;
