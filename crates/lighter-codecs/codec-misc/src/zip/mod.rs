//! ZIP and its derivatives (JAR, XPI, wheels, CBZ...): every entry is rewritten with Zopfli,
//! Stored entries are deflated when that helps, everything else (encrypted entries, other
//! methods, entries that do not shrink) is copied byte for byte. Names, order, timestamps,
//! permissions, comments and extra fields are kept. Lossless and Balanced leave every entry's
//! contents bit-identical; Aggressive additionally sends media entries through their own codec.

mod format;

use std::borrow::Cow;
use std::io::{self, BufReader, Read, Write};

use lighter_plugin_sdk::common::{Intensity, reserved};
use lighter_plugin_sdk::host::{EmbeddedRequest, host};
use lighter_plugin_sdk::{
    CodecError, CodecPlugin, InputSource, OutputMeta, ParamDef, ParamValue, ProgressSink, ResolvedConfig, groups,
};
use rayon::prelude::*;

use crate::common::{Finished, KIB, MIB, Output, already_optimal, check_cancelled, corrupt, from_io, note_target};
use crate::deflate::{Effort, Inflater, deflate, deflate_stream, inflate_exact};
use format::{
    Archive, Entry, METHOD_DEFLATE, METHOD_STORED, ParseError, Source, Written, central_header, local_header,
    local_zip64, without_zip64, write_end,
};

/// Entries above this are streamed through scratch files instead of memory.
const LARGE_ENTRY: u64 = 64 * MIB;
/// Bytes of entries (compressed + uncompressed) held in memory by one parallel batch.
const BATCH_BUDGET: u64 = 384 * MIB;
/// Media entries larger than this are not routed (their codecs need them in memory).
const MAX_ROUTED: u64 = 64 * MIB;

const MEDIA: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "avif", "bmp", "tif", "tiff", "mp3", "m4a", "aac", "ogg", "opus", "flac",
    "wav", "mp4", "m4v", "mov", "webm", "mkv", "avi",
];

/// ZIP archives and ZIP-based packages that are not documents.
#[derive(Debug, Default)]
pub struct ZipCodec;

impl CodecPlugin for ZipCodec {
    fn id(&self) -> &'static str {
        "zip"
    }

    fn group_id(&self) -> &'static str {
        groups::MISC
    }

    fn display_name(&self) -> &'static str {
        "ZIP"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["zip", "jar", "war", "ear", "aar", "xpi", "whl", "nupkg", "vsix", "cbz", "kmz", "apk", "ipa", "appx", "msix"]
    }

    fn sniff(&self, header: &[u8]) -> u8 {
        sniff(header)
    }

    fn config_schema(&self) -> &'static [ParamDef] {
        &[]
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

/// 200 for a ZIP; 20 when it is an OOXML/ODF/EPUB document, which the docs codecs own.
fn sniff(header: &[u8]) -> u8 {
    if header.starts_with(b"PK\x05\x06") {
        return 200;
    }
    if !header.starts_with(b"PK\x03\x04") {
        return 0;
    }
    let first_name = header.get(26..28).and_then(|len| {
        let len = usize::from(u16::from_le_bytes([len[0], len[1]]));
        header.get(30..30 + len)
    });
    if first_name == Some(b"mimetype") || memchr::memmem::find(header, b"[Content_Types].xml").is_some() {
        20
    } else {
        200
    }
}

struct Ctx<'a> {
    intensity: Intensity,
    /// The config media entries are sent with: the job's, with `__threads` shared among the
    /// entries that run side by side.
    media_config: &'a ResolvedConfig,
    sink: &'a dyn ProgressSink,
    route_media: bool,
    scratch: &'a std::path::Path,
}

/// What to write for one entry.
enum Choice {
    /// The original local header, data and descriptor, byte for byte.
    Raw,
    New {
        method: u16,
        data: Finished,
        crc: u32,
        size: u64,
        routed: bool,
    },
}

fn open_source(input: &InputSource) -> Result<Source<'_>, CodecError> {
    if let Some(bytes) = input.bytes() {
        return Ok(Source::Memory(bytes));
    }
    let path = input.path().ok_or_else(|| CodecError::Other("input has neither a path nor bytes".into()))?;
    Ok(Source::File(std::fs::File::open(path)?, input.len()))
}

fn has(archive: &Archive, name: &str) -> bool {
    archive.entries.iter().any(|e| e.name == name.as_bytes())
}

/// Packages whose signatures cover the compressed bytes are left alone.
fn decline(archive: &Archive) -> Option<&'static str> {
    if archive.apk_signing_block || (has(archive, "AndroidManifest.xml") && has(archive, "classes.dex")) {
        return Some("Android packages are left unchanged: recompressing breaks their signature and alignment");
    }
    if has(archive, "AppxSignature.p7x") || has(archive, "AppxBlockMap.xml") {
        return Some("MSIX/APPX packages are left unchanged: their block map signs the compressed bytes");
    }
    if has(archive, ".signature.p7s") {
        return Some("signed NuGet packages are left unchanged: the signature covers the archive bytes");
    }
    None
}

/// JAR signatures cover entry contents, which stay bit-identical; media routing would not.
fn signed_jar(archive: &Archive) -> bool {
    archive.entries.iter().any(|e| {
        let name = e.name.to_ascii_uppercase();
        name.starts_with(b"META-INF/") && [&b".SF"[..], b".RSA", b".DSA", b".EC"].iter().any(|ext| name.ends_with(ext))
    })
}

fn is_media(name: &[u8]) -> bool {
    let name = String::from_utf8_lossy(name);
    let ext = crate::common::extension_of(&name);
    MEDIA.contains(&ext.as_str())
}

fn entry_error(entry: &Entry, error: CodecError) -> CodecError {
    match error {
        CodecError::Corrupt(m) => corrupt(format!("ZIP entry \"{}\": {m}", entry.name_lossy())),
        CodecError::LimitExceeded(m) => CodecError::LimitExceeded(format!("ZIP entry \"{}\": {m}", entry.name_lossy())),
        other => other,
    }
}

fn compress(input: &InputSource, config: &ResolvedConfig, sink: &dyn ProgressSink) -> Result<OutputMeta, CodecError> {
    let source = open_source(input)?;
    let archive = match format::parse(&source) {
        Ok(archive) => archive,
        Err(ParseError::Decline(reason)) => return Err(already_optimal(reason)),
        Err(ParseError::Invalid(error)) => return Err(error),
    };
    if let Some(reason) = decline(&archive) {
        return Err(already_optimal(reason));
    }
    format::check_expansion(&archive.entries, input.len())?;
    let signed = signed_jar(&archive);
    let intensity = config.intensity();
    let threads = config.thread_budget().max(1);
    let ctx = Ctx {
        intensity,
        media_config: config,
        sink,
        route_media: intensity == Intensity::Aggressive && !signed,
        scratch: input.scratch(),
    };

    let entries = &archive.entries;
    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_by_key(|&i| entries[i].local_offset);
    let first = order.first().copied();
    let total_work = entries.iter().map(|e| e.compressed).sum::<u64>().max(1);
    let mut done = 0u64;

    let mut output = Output::new(input.scratch(), input.len())?;
    let mut written: Vec<Option<Written>> = vec![None; entries.len()];
    let mut routed = 0usize;
    let mut next = 0;
    while next < order.len() {
        check_cancelled(sink)?;
        let index = order[next];
        if is_large(&entries[index]) {
            let choice =
                transform_large(&entries[index], &source, &ctx).map_err(|e| entry_error(&entries[index], e))?;
            routed += usize::from(matches!(choice, Choice::New { routed: true, .. }));
            written[index] = Some(emit(&mut output, &source, &entries[index], choice)?);
            done += entries[index].compressed;
            next += 1;
        } else {
            let mut batch = Vec::new();
            let mut budget = 0u64;
            while next < order.len() && !is_large(&entries[order[next]]) {
                let entry = &entries[order[next]];
                let cost = if entry.decodable() { entry.compressed + entry.size } else { 0 };
                if !batch.is_empty() && budget + cost > BATCH_BUDGET {
                    break;
                }
                budget += cost;
                batch.push(order[next]);
                next += 1;
            }
            let raws = batch
                .iter()
                .map(|&i| {
                    let entry = &entries[i];
                    if entry.decodable() {
                        source.bytes(entry.data_offset, entry.compressed).map(Some)
                    } else {
                        Ok(None)
                    }
                })
                .collect::<Result<Vec<_>, _>>()?;
            // Up to `threads` entries run at once; media codecs they start split the budget.
            let shared = ctx.route_media.then(|| share_threads(config, threads, batch.len()));
            let batch_ctx = Ctx { media_config: shared.as_ref().unwrap_or(config), ..ctx };
            let choices: Vec<Result<Choice, CodecError>> = batch
                .par_iter()
                .zip(raws.par_iter())
                .map(|(&i, raw)| match raw {
                    Some(raw) => transform(&entries[i], Some(i) == first, raw, &batch_ctx)
                        .map_err(|e| entry_error(&entries[i], e)),
                    None => Ok(Choice::Raw),
                })
                .collect();
            drop(raws);
            for (&i, choice) in batch.iter().zip(choices) {
                let choice = choice?;
                routed += usize::from(matches!(choice, Choice::New { routed: true, .. }));
                written[i] = Some(emit(&mut output, &source, &entries[i], choice)?);
                done += entries[i].compressed;
            }
        }
        sink.progress((done * 85 / total_work) as u8);
    }

    let written: Vec<Written> = written
        .into_iter()
        .map(|w| w.ok_or_else(|| CodecError::Other("ZIP entry was not written".into())))
        .collect::<Result<_, _>>()?;
    let cd_offset = output.len();
    for (entry, w) in entries.iter().zip(&written) {
        output.write_all(&central_header(entry, w)?)?;
    }
    let cd_size = output.len() - cd_offset;
    write_end(&mut output, entries.len() as u64, cd_offset, cd_size, &archive.comment)?;
    if output.len() >= input.len() {
        return Err(already_optimal("ZIP is already optimally compressed"));
    }
    let finished = output.finish()?;

    check_cancelled(sink)?;
    sink.progress(88);
    verify(&finished, &source, &archive, &written, sink)
        .map_err(|e| CodecError::Other(format!("rewritten ZIP failed verification: {e}")))?;
    sink.progress(100);
    let len = finished.len();
    let mut meta = finished.into_meta(input.extension())?;
    if routed > 0 {
        meta = meta.with_note(format!("{routed} media entr{} recompressed", if routed == 1 { "y" } else { "ies" }));
    }
    if signed && intensity == Intensity::Aggressive {
        meta = meta.with_note("signed JAR: entry contents kept bit-identical so the signature stays valid");
    }
    Ok(note_target(meta, config, len))
}

/// `config` with each of `entries` parallel entries' share of the job's `threads`.
fn share_threads(config: &ResolvedConfig, threads: usize, entries: usize) -> ResolvedConfig {
    let share = threads / threads.min(entries).max(1);
    config.clone().with(reserved::THREADS, ParamValue::Number(share.max(1) as f64))
}

fn is_large(entry: &Entry) -> bool {
    entry.decodable() && (entry.size > LARGE_ENTRY || entry.compressed > LARGE_ENTRY)
}

/// Zopfli is pointless on data a fast Deflate cannot shrink (JPEG, MP4, nested archives).
fn compressible(sample: &[u8]) -> bool {
    if sample.len() <= 64 * KIB as usize {
        return true;
    }
    let sample = &sample[..sample.len().min(256 * KIB as usize)];
    let mut encoder = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
    if encoder.write_all(sample).is_err() {
        return true;
    }
    encoder.finish().map_or(true, |packed| packed.len() * 100 < sample.len() * 98)
}

fn transform(entry: &Entry, first: bool, raw: &[u8], ctx: &Ctx<'_>) -> Result<Choice, CodecError> {
    check_cancelled(ctx.sink)?;
    let mut content: Cow<'_, [u8]> = match entry.method {
        METHOD_STORED => {
            if raw.len() as u64 != entry.size {
                return Err(corrupt("stored size does not match its directory record"));
            }
            Cow::Borrowed(raw)
        }
        _ => Cow::Owned(inflate_exact(raw, entry.size as usize)?),
    };
    if crc32fast::hash(&content) != entry.crc {
        return Err(corrupt("CRC-32 mismatch: the entry is damaged"));
    }
    let mut crc = entry.crc;
    let mut routed = false;
    if ctx.route_media && entry.size <= MAX_ROUTED && is_media(&entry.name) {
        let name = entry.name_lossy();
        let request =
            EmbeddedRequest { data: &content, name_hint: &name, config: ctx.media_config, ..Default::default() };
        match host().compress_embedded(request, ctx.sink) {
            Ok(Some(result)) if result.data.len() < content.len() => {
                crc = crc32fast::hash(&result.data);
                content = Cow::Owned(result.data);
                routed = true;
            }
            Err(CodecError::Cancelled) => return Err(CodecError::Cancelled),
            // A media codec that cannot improve or read this entry leaves it as it is.
            Ok(_) | Err(_) => {}
        }
    }
    let size = content.len() as u64;
    let keep_stored = first && entry.name == b"mimetype";
    let worth = !keep_stored
        && !content.is_empty()
        && (entry.method != METHOD_DEFLATE || routed || entry.compressed * 100 < entry.size * 99)
        && compressible(&content);
    let deflated = if worth { Some(deflate(&content, Effort::new(ctx.intensity, size), ctx.sink)?) } else { None };

    // Whole-entry costs: a copy keeps its data descriptor and zip64 local field, a rewrite drops
    // both. A routed result that loses to the original is dropped with it.
    let header = entry.rewritten_header_len(false);
    let raw_len = entry.raw_len();
    let stored_len = header + size;
    let deflated_len = deflated.as_ref().map_or(u64::MAX, |d| header + d.len() as u64);
    if raw_len <= stored_len && raw_len <= deflated_len {
        return Ok(Choice::Raw);
    }
    if stored_len <= deflated_len {
        return Ok(Choice::New {
            method: METHOD_STORED,
            data: Finished::Memory(content.into_owned()),
            crc,
            size,
            routed,
        });
    }
    let data = deflated.map(Finished::Memory).ok_or_else(|| CodecError::Other("no deflate candidate".into()))?;
    Ok(Choice::New { method: METHOD_DEFLATE, data, crc, size, routed })
}

/// CRC and length of everything read through it.
struct Counted<R> {
    inner: R,
    crc: crc32fast::Hasher,
    len: u64,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.crc.update(&buf[..n]);
        self.len += n as u64;
        Ok(n)
    }
}

/// An entry's decoded content as a stream.
fn content_reader<'a>(source: &'a Source<'a>, entry: &Entry) -> Box<dyn Read + Send + 'a> {
    let region = BufReader::with_capacity(256 * KIB as usize, source.region(entry.data_offset, entry.compressed));
    if entry.method == METHOD_DEFLATE { Box::new(Inflater::new(region, entry.size)) } else { Box::new(region) }
}

fn check_content(entry: &Entry, crc: u32, len: u64) -> Result<(), CodecError> {
    if len != entry.size {
        return Err(corrupt(format!("decodes to {len} bytes, its directory says {}", entry.size)));
    }
    if crc != entry.crc {
        return Err(corrupt("CRC-32 mismatch: the entry is damaged"));
    }
    Ok(())
}

/// Large entries stream from the archive through Zopfli into a scratch file.
fn transform_large(entry: &Entry, source: &Source<'_>, ctx: &Ctx<'_>) -> Result<Choice, CodecError> {
    let sample_len = entry.compressed.min(MIB);
    let squeezable = match entry.method {
        METHOD_STORED => compressible(&source.bytes(entry.data_offset, sample_len)?),
        _ => entry.compressed * 100 < entry.size * 99,
    };
    let shrink_to_stored = entry.method == METHOD_DEFLATE && entry.compressed > entry.size;
    if !squeezable && !shrink_to_stored {
        return Ok(Choice::Raw);
    }
    let mut reader = Counted { inner: content_reader(source, entry), crc: crc32fast::Hasher::new(), len: 0 };
    let mut out = Output::new(ctx.scratch, entry.size)?;
    let method = if squeezable {
        deflate_stream(&mut reader, Effort::new(ctx.intensity, entry.size), ctx.sink, &mut out)?;
        METHOD_DEFLATE
    } else {
        io::copy(&mut reader, &mut out).map_err(from_io)?;
        METHOD_STORED
    };
    check_content(entry, reader.crc.clone().finalize(), reader.len)?;
    if entry.rewritten_header_len(local_zip64(entry.size, out.len())) + out.len() >= entry.raw_len() {
        return Ok(Choice::Raw);
    }
    Ok(Choice::New { method, data: out.finish()?, crc: entry.crc, size: entry.size, routed: false })
}

fn emit(output: &mut Output, source: &Source<'_>, entry: &Entry, choice: Choice) -> Result<Written, CodecError> {
    let offset = output.len();
    match choice {
        Choice::Raw => {
            let mut region = source.region(entry.local_offset, entry.end() - entry.local_offset);
            io::copy(&mut region, output).map_err(from_io)?;
            Ok(Written {
                offset,
                version_needed: entry.version_needed,
                flags: entry.flags,
                method: entry.method,
                crc: entry.crc,
                compressed: entry.compressed,
                size: entry.size,
            })
        }
        Choice::New { method, data, crc, size, .. } => {
            let compressed = data.len();
            let zip64 = size >= 0xFFFF_FFFF || compressed >= 0xFFFF_FFFF || offset >= 0xFFFF_FFFF;
            let base = if method == METHOD_DEFLATE { 20 } else { 10 };
            // Bits 1-2 describe the Deflate level ("maximum" here); bit 3 (data descriptor) is
            // dropped because the sizes are now in the header.
            let flags =
                (entry.flags & !(format::FLAG_DESCRIPTOR | 0b110)) | if method == METHOD_DEFLATE { 0b010 } else { 0 };
            let written =
                Written { offset, version_needed: if zip64 { 45 } else { base }, flags, method, crc, compressed, size };
            let Ok(header) = local_header(entry, &written) else {
                // The extra block has no room for zip64 sizes: keep the entry as it was.
                return emit(output, source, entry, Choice::Raw);
            };
            output.write_all(&header)?;
            io::copy(&mut data.reader()?, output).map_err(from_io)?;
            Ok(written)
        }
    }
}

/// Re-reads the result: same entries in the same order with the same metadata, every decodable
/// entry's CRC recomputed from its new data, every copied entry's bytes compared.
fn verify(
    finished: &Finished,
    original_source: &Source<'_>,
    original: &Archive,
    written: &[Written],
    sink: &dyn ProgressSink,
) -> Result<(), CodecError> {
    let source = match finished {
        Finished::Memory(bytes) => Source::Memory(bytes),
        Finished::File(file, len) => Source::File(file.reopen()?, *len),
    };
    let archive = format::parse(&source).map_err(|e| match e {
        ParseError::Invalid(e) => e,
        ParseError::Decline(reason) => CodecError::Other(reason),
    })?;
    if archive.entries.len() != original.entries.len() || archive.comment != original.comment {
        return Err(CodecError::Other("entry count or archive comment changed".into()));
    }
    archive.entries.par_iter().zip(&original.entries).zip(written).try_for_each(|((new, old), w)| {
        check_cancelled(sink)?;
        let same_meta = new.name == old.name
            && new.comment == old.comment
            && new.time == old.time
            && new.date == old.date
            && new.internal_attrs == old.internal_attrs
            && new.external_attrs == old.external_attrs
            && new.made_by == old.made_by
            && without_zip64(&new.central_extra) == without_zip64(&old.central_extra)
            && without_zip64(&new.local_extra) == without_zip64(&old.local_extra)
            && new.flags == w.flags
            && new.version_needed == w.version_needed
            && new.method == w.method
            && new.crc == w.crc
            && new.size == w.size
            && new.compressed == w.compressed;
        if !same_meta {
            return Err(CodecError::Other(format!("metadata of \"{}\" changed", old.name_lossy())));
        }
        if new.decodable() {
            let mut reader = Counted { inner: content_reader(&source, new), crc: crc32fast::Hasher::new(), len: 0 };
            io::copy(&mut reader, &mut io::sink()).map_err(from_io)?;
            check_content(new, reader.crc.clone().finalize(), reader.len).map_err(|e| entry_error(new, e))
        } else {
            let digest =
                |s: &Source<'_>, e: &Entry| crate::common::digest_reader(s.region(e.data_offset, e.compressed));
            if digest(&source, new)? != digest(original_source, old)? {
                return Err(CodecError::Other(format!("copied entry \"{}\" differs", old.name_lossy())));
            }
            Ok(())
        }
    })
}

#[cfg(test)]
mod tests;
