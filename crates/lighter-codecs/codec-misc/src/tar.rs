//! Tarballs: `.tar` (converted to `.tar.zst` under ARCHIVE=Zstd, otherwise left alone),
//! `.tar.gz`/`.tgz` (Zopfli recompression or conversion), `.tar.xz` and `.tar.zst` (re-encoded at
//! the maximum level when smaller). Plain `.xz`/`.zst` streams are recompressed the same way.
//!
//! The tar bytes themselves are never rewritten; they are streamed through a structural
//! validator that rejects path traversal, absolute names and truncated archives.

use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};

use lighter_plugin_sdk::{
    CodecError, CodecPlugin, InputSource, OutputMeta, ParamDef, ProgressSink, ResolvedConfig, groups,
};
use memchr::memchr;

use crate::common::{
    Digest, Finished, KIB, MIB, Output, Tracked, already_optimal, check_cancelled, corrupt, digest_reader, from_io,
    limit, note_target, open_input, to_io,
};
use crate::gzip::{self, GzipReader, expansion_cap};
use crate::streams::{
    SNIFF_MEMORY, Wrapper, ZstdFrames, ZstdSettings, decode_error, decoded_prefix, is_seekable_zstd, xz_check,
    xz_reader, xz_writer, zstd_content_size, zstd_encoder,
};

const BLOCK: usize = 512;
/// PAX and GNU long-name payloads larger than this are refused.
const MAX_META: u64 = MIB;
const CHUNK: usize = MIB as usize;

/// Tarballs and their compressed forms.
#[derive(Debug, Default)]
pub struct TarCodec;

impl CodecPlugin for TarCodec {
    fn id(&self) -> &'static str {
        "tar"
    }

    fn group_id(&self) -> &'static str {
        groups::MISC
    }

    fn display_name(&self) -> &'static str {
        "TAR"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["tar", "tgz", "txz", "tzst", "xz", "zst"]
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

/// 120 for a plain tar header, 210 for a compressed tarball, 150 for other xz/zstd streams
/// (no other codec handles those), 0 for gzip that is not a tarball (the gz codec's).
fn sniff(header: &[u8]) -> u8 {
    let wrapper = Wrapper::detect(header);
    if wrapper == Wrapper::Plain {
        return if header.len() >= BLOCK && header_checksum_ok(header) {
            if &header[257..262] == b"ustar" { 120 } else { 100 }
        } else {
            0
        };
    }
    let prefix = decoded_prefix(wrapper, header, BLOCK, SNIFF_MEMORY);
    let tar = prefix.len() >= BLOCK && header_checksum_ok(&prefix);
    match (wrapper, tar) {
        (_, true) => 210,
        (Wrapper::Gzip, false) => 0,
        _ => 150,
    }
}

/// True when `block` is a tar header with a valid checksum (unsigned or historic signed sum).
pub(crate) fn header_checksum_ok(block: &[u8]) -> bool {
    if block.len() < BLOCK || block[..BLOCK].iter().all(|&b| b == 0) {
        return false;
    }
    let Ok(stored) = parse_number(&block[148..156]) else { return false };
    let (mut unsigned, mut signed) = (0u64, 0i64);
    for (i, &b) in block[..BLOCK].iter().enumerate() {
        let b = if (148..156).contains(&i) { b' ' } else { b };
        unsigned += u64::from(b);
        signed += i64::from(b as i8);
    }
    stored == unsigned || i64::try_from(stored).is_ok_and(|s| s == signed)
}

/// Octal (NUL/space terminated) or GNU base-256 number field.
fn parse_number(field: &[u8]) -> Result<u64, CodecError> {
    if field[0] & 0x80 != 0 {
        if field[0] != 0x80 {
            return Err(corrupt("tar header holds a negative or oversized number"));
        }
        let mut value = 0u64;
        for &b in &field[1..] {
            if value >> 56 != 0 {
                return Err(corrupt("tar header number overflows"));
            }
            value = value << 8 | u64::from(b);
        }
        return Ok(value);
    }
    let mut value = 0u64;
    let mut seen = false;
    for &b in field {
        match b {
            b'0'..=b'7' => {
                value = value
                    .checked_mul(8)
                    .map(|v| v + u64::from(b - b'0'))
                    .ok_or_else(|| corrupt("tar header number overflows"))?;
                seen = true;
            }
            b' ' | 0 if seen => break,
            b' ' | 0 => {}
            _ => return Err(corrupt("tar header holds an invalid number")),
        }
    }
    Ok(value)
}

fn padded(size: u64) -> u64 {
    size.div_ceil(BLOCK as u64) * BLOCK as u64
}

fn c_string(field: &[u8]) -> &[u8] {
    &field[..memchr(0, field).unwrap_or(field.len())]
}

/// Refuses names that would land outside the extraction folder.
fn check_path(path: &[u8], what: &str) -> Result<(), CodecError> {
    let shown = String::from_utf8_lossy(path);
    let absolute = matches!(path.first(), Some(b'/' | b'\\'))
        || (path.len() >= 2 && path[1] == b':' && path[0].is_ascii_alphabetic());
    if absolute {
        return Err(CodecError::Unsupported(format!(
            "tar {what} \"{shown}\" is an absolute path; refusing an archive that writes outside its folder"
        )));
    }
    if path.split(|&c| c == b'/' || c == b'\\').any(|part| part == b"..") {
        return Err(CodecError::Unsupported(format!(
            "tar {what} \"{shown}\" climbs out of the archive folder (..); refusing it"
        )));
    }
    Ok(())
}

struct Capture {
    kind: u8,
    remaining: u64,
    padding: u64,
    data: Vec<u8>,
}

/// Streaming structural check of a tar archive (ustar, GNU and PAX).
#[derive(Default)]
pub(crate) struct TarValidator {
    block: Vec<u8>,
    skip: u64,
    capture: Option<Capture>,
    path: Option<Vec<u8>>,
    link: Option<Vec<u8>>,
    pax_size: Option<u64>,
    /// Size of a link/device/directory entry: POSIX says no data follows, some writers add it.
    maybe_data: u64,
    /// Old-GNU sparse headers continue in extension blocks; the entry data follows them.
    sparse_data: Option<u64>,
    zero_blocks: u8,
    ended: bool,
    offset: u64,
    pub(crate) entries: u64,
}

impl TarValidator {
    pub(crate) fn feed(&mut self, mut data: &[u8]) -> Result<(), CodecError> {
        while !data.is_empty() {
            if self.ended {
                // Bytes after the end-of-archive marker are record padding; they are kept as-is.
                self.offset += data.len() as u64;
                return Ok(());
            }
            if let Some(capture) = &mut self.capture {
                let take = (capture.remaining.min(data.len() as u64)) as usize;
                capture.data.extend_from_slice(&data[..take]);
                capture.remaining -= take as u64;
                self.offset += take as u64;
                data = &data[take..];
                if capture.remaining == 0 {
                    self.finish_capture()?;
                }
                continue;
            }
            if self.skip > 0 {
                let take = self.skip.min(data.len() as u64) as usize;
                self.skip -= take as u64;
                self.offset += take as u64;
                data = &data[take..];
                continue;
            }
            let take = (BLOCK - self.block.len()).min(data.len());
            self.block.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.block.len() == BLOCK {
                self.header()?;
                self.offset += BLOCK as u64;
                self.block.clear();
            }
        }
        Ok(())
    }

    pub(crate) fn finish(&mut self) -> Result<(), CodecError> {
        if self.capture.is_some() || self.skip > 0 || !self.block.is_empty() || self.sparse_data.is_some() {
            return Err(corrupt("tar archive is truncated"));
        }
        if !self.ended && self.entries == 0 && self.zero_blocks == 0 {
            return Err(corrupt("not a tar archive: no entries"));
        }
        Ok(())
    }

    fn header(&mut self) -> Result<(), CodecError> {
        if let Some(size) = self.sparse_data {
            if self.block[504] == 0 {
                self.sparse_data = None;
                self.skip = padded(size);
            }
            return Ok(());
        }
        if self.block.iter().all(|&b| b == 0) {
            self.maybe_data = 0;
            self.zero_blocks += 1;
            self.ended = self.zero_blocks >= 2;
            return Ok(());
        }
        if !header_checksum_ok(&self.block) {
            if self.maybe_data > 0 {
                // The previous link/directory entry did carry data; this block is part of it.
                self.skip = padded(self.maybe_data) - BLOCK as u64;
                self.maybe_data = 0;
                return Ok(());
            }
            return Err(corrupt(format!("tar header at byte {} is damaged (checksum mismatch)", self.offset)));
        }
        self.maybe_data = 0;
        self.zero_blocks = 0;
        let typeflag = self.block[156];
        let size = match self.pax_size.take() {
            Some(size) => size,
            None => parse_number(&self.block[124..136])?,
        };
        match typeflag {
            b'L' | b'K' | b'x' | b'g' => {
                if size > MAX_META {
                    return Err(limit(format!("tar extended header of {size} bytes exceeds the 1 MiB limit")));
                }
                self.capture =
                    Some(Capture { kind: typeflag, remaining: size, padding: padded(size) - size, data: Vec::new() });
                if size == 0 {
                    self.finish_capture()?;
                }
            }
            _ => {
                let path = match self.path.take() {
                    Some(path) => path,
                    None => self.ustar_name(),
                };
                check_path(&path, "entry")?;
                let link = self.link.take();
                if typeflag == b'1' {
                    let target = link.unwrap_or_else(|| c_string(&self.block[157..257]).to_vec());
                    check_path(&target, "hard link target")?;
                }
                self.entries += 1;
                match typeflag {
                    b'1'..=b'6' => self.maybe_data = size,
                    b'S' if self.block[482] != 0 => self.sparse_data = Some(size),
                    _ => self.skip = padded(size),
                }
            }
        }
        Ok(())
    }

    fn ustar_name(&self) -> Vec<u8> {
        let name = c_string(&self.block[..100]);
        let posix = &self.block[257..263] == b"ustar\0";
        let prefix = if posix { c_string(&self.block[345..500]) } else { &[] };
        if prefix.is_empty() { name.to_vec() } else { [prefix, b"/", name].concat() }
    }

    fn finish_capture(&mut self) -> Result<(), CodecError> {
        let Some(capture) = self.capture.take() else { return Ok(()) };
        self.skip = capture.padding;
        match capture.kind {
            b'L' => self.path = Some(c_string(&capture.data).to_vec()),
            b'K' => self.link = Some(c_string(&capture.data).to_vec()),
            b'x' => {
                for (key, value) in pax_records(&capture.data)? {
                    match key {
                        b"path" | b"GNU.sparse.name" => {
                            check_path(value, "entry")?;
                            if key == b"GNU.sparse.name" || self.path.is_none() {
                                self.path = Some(value.to_vec());
                            }
                        }
                        b"linkpath" => self.link = Some(value.to_vec()),
                        b"size" => {
                            let text = std::str::from_utf8(value).map_err(|_| corrupt("invalid PAX size"))?;
                            self.pax_size = Some(text.parse().map_err(|_| corrupt("invalid PAX size"))?);
                        }
                        _ => {}
                    }
                }
            }
            _ => {
                pax_records(&capture.data)?;
            }
        }
        Ok(())
    }
}

/// A PAX record's key and value.
type PaxRecord<'a> = (&'a [u8], &'a [u8]);

/// `"<len> <key>=<value>\n"` records of a PAX extended header.
fn pax_records(mut data: &[u8]) -> Result<Vec<PaxRecord<'_>>, CodecError> {
    let bad = || corrupt("tar PAX header is malformed");
    let mut records = Vec::new();
    while !data.is_empty() && data.iter().any(|&b| b != 0) {
        let space = memchr(b' ', data).ok_or_else(bad)?;
        let len: usize = std::str::from_utf8(&data[..space]).ok().and_then(|s| s.parse().ok()).ok_or_else(bad)?;
        if len <= space + 1 || len > data.len() || data[len - 1] != b'\n' {
            return Err(bad());
        }
        let record = &data[space + 1..len - 1];
        let eq = memchr(b'=', record).ok_or_else(bad)?;
        records.push((&record[..eq], &record[eq + 1..]));
        data = &data[len..];
    }
    Ok(records)
}

/// What the ARCHIVE group parameter asks for.
fn wants_zstd(config: &ResolvedConfig) -> bool {
    config.enum_index(&crate::ARCHIVE) == 1
}

/// Output extension of a conversion. The core names the result from the input's whole extension,
/// so `x.tar`, `x.tgz`, `x.tar.gz`, `x.tar.xz` and a tarball named `x.gz` all become `x.tar.zst`.
const CONVERTED_EXTENSION: &str = "tar.zst";

/// Facts gathered from the header and the file's tail before decoding.
struct Probe {
    wrapper: Wrapper,
    is_tar: bool,
    size_hint: Option<u64>,
}

fn probe(input: &InputSource) -> Result<Probe, CodecError> {
    let header = input.header();
    let wrapper = Wrapper::detect(header);
    let prefix = decoded_prefix(wrapper, header, BLOCK, u64::MAX);
    let is_tar = prefix.len() >= BLOCK && header_checksum_ok(&prefix);
    let size_hint = match wrapper {
        Wrapper::Plain => Some(input.len()),
        Wrapper::Gzip => {
            // ISIZE of the last member: exact for single-member files under 4 GiB.
            let tail = read_tail(input, 4)?;
            let isize = u64::from(u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]));
            Some(isize.max(input.len()))
        }
        Wrapper::Zstd => zstd_content_size(header).or(Some(input.len().saturating_mul(5))),
        Wrapper::Xz => Some(input.len().saturating_mul(5)),
    };
    Ok(Probe { wrapper, is_tar, size_hint })
}

fn read_tail(input: &InputSource, n: usize) -> Result<Vec<u8>, CodecError> {
    let mut tail = vec![0u8; n];
    if input.len() < n as u64 {
        return Err(corrupt("file is truncated"));
    }
    let mut reader = input.open()?;
    reader.seek(SeekFrom::End(-(n as i64)))?;
    reader.read_exact(&mut tail)?;
    Ok(tail)
}

fn compress(input: &InputSource, config: &ResolvedConfig, sink: &dyn ProgressSink) -> Result<OutputMeta, CodecError> {
    let probe = probe(input)?;
    let zstd = wants_zstd(config);
    if probe.wrapper == Wrapper::Plain {
        if !probe.is_tar {
            return Err(CodecError::Unsupported("not a tar archive or a gzip/xz/zstd stream".into()));
        }
        if !zstd {
            return Err(already_optimal(
                "plain .tar is left as is with ARCHIVE=Keep; choose Zstd to convert it to .tar.zst",
            ));
        }
    }
    if probe.wrapper == Wrapper::Zstd && is_seekable_zstd(&read_tail(input, 4)?) {
        return Err(already_optimal("seekable zstd is left unchanged to keep its frame index valid"));
    }

    let convert = zstd && probe.is_tar && probe.wrapper != Wrapper::Zstd;
    if convert {
        let target = Target::Zstd { extension: CONVERTED_EXTENSION };
        if let Some(meta) = transcode(input, config, sink, &probe, target)? {
            return Ok(meta);
        }
        if probe.wrapper == Wrapper::Plain {
            return Err(already_optimal("zstd does not make this tarball smaller"));
        }
    }
    match probe.wrapper {
        Wrapper::Gzip => {
            let mut validator = TarValidator::default();
            gzip::recompress(input, config, sink, probe.is_tar.then_some(&mut validator))
        }
        Wrapper::Xz | Wrapper::Zstd => {
            let target = if probe.wrapper == Wrapper::Xz {
                Target::Xz { check: xz_check(input.header()) }
            } else {
                Target::Zstd { extension: "" }
            };
            match transcode(input, config, sink, &probe, target)? {
                Some(meta) => Ok(meta),
                None => {
                    Err(already_optimal(format!("{} stream is already optimally compressed", probe.wrapper.name())))
                }
            }
        }
        Wrapper::Plain => Err(already_optimal("zstd does not make this tarball smaller")),
    }
}

#[derive(Debug, Clone, Copy)]
enum Target {
    /// Empty extension: keep the input's.
    Zstd {
        extension: &'static str,
    },
    Xz {
        check: xz_native::Check,
    },
}

/// Decoded payload of the input, whatever its wrapper.
fn decoded_reader<'a>(
    input: &'a InputSource,
    wrapper: Wrapper,
    sink: &'a dyn ProgressSink,
) -> Result<Box<dyn Read + 'a>, CodecError> {
    let compressed = BufReader::with_capacity(MIB as usize, Tracked::new(open_input(input)?, sink, input.len(), 0, 85));
    let cap = expansion_cap(input.len());
    Ok(match wrapper {
        Wrapper::Plain => Box::new(compressed),
        Wrapper::Gzip => Box::new(GzipReader::new(compressed, cap)),
        Wrapper::Xz => Box::new(Capped { inner: xz_reader(compressed), left: cap }),
        Wrapper::Zstd => Box::new(ZstdFrames::new(compressed, cap)),
    })
}

/// Fails with `LimitExceeded` once more than `left` bytes were read.
struct Capped<R> {
    inner: R,
    left: u64,
}

impl<R: Read> Read for Capped<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.left = self.left.checked_sub(n as u64).ok_or_else(|| to_io(limit("decompression-bomb guard")))?;
        Ok(n)
    }
}

/// Re-encodes the payload as zstd or xz. `None` when the result is not smaller.
fn transcode(
    input: &InputSource,
    config: &ResolvedConfig,
    sink: &dyn ProgressSink,
    probe: &Probe,
    target: Target,
) -> Result<Option<OutputMeta>, CodecError> {
    check_cancelled(sink)?;
    let intensity = config.intensity();
    let mut reader = decoded_reader(input, probe.wrapper, sink)?;
    let mut validator = probe.is_tar.then(TarValidator::default);
    let mut digest = Digest::default();
    let output = Output::new(input.scratch(), input.len())?;
    let wrapper = probe.wrapper;
    let pump =
        |reader: &mut dyn Read, digest: &mut Digest, validator: &mut Option<TarValidator>, out: &mut dyn Write| {
            let mut buf = vec![0u8; CHUNK];
            loop {
                let n = match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(bomb_or(decode_error(e, wrapper), input.len())),
                };
                if let Some(validator) = validator.as_mut() {
                    validator.feed(&buf[..n])?;
                }
                digest.update(&buf[..n]);
                out.write_all(&buf[..n]).map_err(from_io)?;
            }
            if let Some(validator) = validator.as_mut() {
                validator.finish()?;
            }
            Ok::<(), CodecError>(())
        };
    let output = match target {
        Target::Zstd { .. } => {
            let exact = (probe.wrapper == Wrapper::Plain).then_some(input.len());
            let settings = ZstdSettings {
                intensity,
                exact_size: exact,
                size_hint: probe.size_hint,
                threads: config.thread_budget(),
            };
            let mut encoder = zstd_encoder(output, settings)?;
            pump(&mut reader, &mut digest, &mut validator, &mut encoder)?;
            encoder.finish().map_err(from_io)?
        }
        Target::Xz { check } => {
            let mut writer = xz_writer(output, intensity, check, probe.size_hint)?;
            pump(&mut reader, &mut digest, &mut validator, &mut writer)?;
            writer.finish().map_err(from_io)?
        }
    };
    drop(reader);
    if output.len() >= input.len() {
        return Ok(None);
    }
    let finished = output.finish()?;

    check_cancelled(sink)?;
    sink.progress(88);
    verify(&finished, target, digest.finish())?;
    sink.progress(100);
    let extension = match target {
        Target::Zstd { extension } if !extension.is_empty() => extension.to_string(),
        _ => input.extension(),
    };
    let len = finished.len();
    let mut meta = finished.into_meta(extension)?;
    if probe.wrapper != Wrapper::Plain && matches!(target, Target::Zstd { extension } if !extension.is_empty()) {
        meta = meta.with_note(format!("converted {} to zstd", probe.wrapper.name()));
    }
    Ok(Some(note_target(meta, config, len)))
}

/// Expansion limit errors from any decoder get one actionable message.
fn bomb_or(error: CodecError, compressed: u64) -> CodecError {
    match error {
        CodecError::LimitExceeded(ref m) if m.contains("bomb") => gzip::bomb_message(error, compressed),
        other => other,
    }
}

/// Decodes the result with the pure-Rust decoders and compares it with the source payload.
fn verify(finished: &Finished, target: Target, expected: (u128, u64)) -> Result<(), CodecError> {
    let reader = BufReader::with_capacity(MIB as usize, finished.reader()?);
    let decoded = match target {
        Target::Zstd { .. } => digest_reader(ZstdFrames::new(reader, u64::MAX)),
        Target::Xz { .. } => {
            let mut xz = xz_reader(reader);
            let mut digest = Digest::default();
            let mut buf = vec![0u8; 256 * KIB as usize];
            loop {
                match xz.read(&mut buf) {
                    Ok(0) => break Ok(digest.finish()),
                    Ok(n) => digest.update(&buf[..n]),
                    Err(e) => break Err(decode_error(e, Wrapper::Xz)),
                }
            }
        }
    }
    .map_err(|e| CodecError::Other(format!("re-encoded stream failed verification: {e}")))?;
    if decoded != expected {
        return Err(CodecError::Other("re-encoded stream failed verification: payload differs".into()));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::common::testing::cancelled_sink;
    use lighter_plugin_sdk::{NullSink, OutputData, ParamValue};

    pub(crate) fn build_tar(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = ::tar::Builder::new(Vec::new());
        for (name, data) in entries {
            let mut header = ::tar::Header::new_ustar();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_mtime(1_700_000_000);
            header.set_entry_type(::tar::EntryType::Regular);
            builder.append_data(&mut header, name, *data).unwrap();
        }
        builder.into_inner().unwrap()
    }

    fn corpus() -> Vec<u8> {
        let mut text = Vec::new();
        for i in 0..5_000u32 {
            text.extend_from_slice(format!("{} log entry {} status=ok\n", i % 97, i % 13).as_bytes());
        }
        build_tar(&[("dir/a.txt", &text), ("dir/b.txt", &text[..text.len() / 2]), ("c.bin", &[7u8; 3000])])
    }

    fn untar(data: &[u8]) -> Vec<(String, Vec<u8>)> {
        let mut archive = ::tar::Archive::new(data);
        archive
            .entries()
            .unwrap()
            .map(|e| {
                let mut e = e.unwrap();
                let mut body = Vec::new();
                e.read_to_end(&mut body).unwrap();
                (e.path().unwrap().to_string_lossy().into_owned(), body)
            })
            .collect()
    }

    fn run(name: &str, data: Vec<u8>, config: &ResolvedConfig) -> Result<(String, Vec<u8>, Vec<String>), CodecError> {
        let dir = tempfile::tempdir().unwrap();
        let input = InputSource::from_bytes(name, data, dir.path());
        let out = TarCodec.compress(&input, config, &NullSink)?;
        let bytes = match out.data {
            OutputData::Bytes(b) => b,
            OutputData::File(p) => std::fs::read(p).unwrap(),
        };
        Ok((out.extension, bytes, out.notes))
    }

    fn zstd_config() -> ResolvedConfig {
        ResolvedConfig::new().with("archive", ParamValue::Enum(1))
    }

    fn gz(data: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    fn unzstd(data: &[u8]) -> Vec<u8> {
        zstd::decode_all(data).unwrap()
    }

    #[test]
    fn plain_tar_keep_and_convert() {
        let tar = corpus();
        let keep = run("logs.tar", tar.clone(), &ResolvedConfig::new()).unwrap_err();
        assert!(matches!(keep, CodecError::AlreadyOptimal(ref m) if m.contains("ARCHIVE")), "{keep:?}");

        let (ext, out, _) = run("logs.tar", tar.clone(), &zstd_config()).unwrap();
        assert_eq!(ext, "tar.zst");
        assert_eq!(unzstd(&out), tar);
        assert_eq!(zstd_content_size(&out), Some(tar.len() as u64));

        let aggressive = zstd_config().with("intensity", ParamValue::Enum(2));
        let (_, ultra, _) = run("logs.tar", tar.clone(), &aggressive).unwrap();
        assert_eq!(unzstd(&ultra), tar);
    }

    #[test]
    fn tgz_recompress_and_convert() {
        let tar = corpus();
        let tgz = gz(&tar);
        let (ext, out, _) = run("logs.tgz", tgz.clone(), &ResolvedConfig::new()).unwrap();
        assert_eq!(ext, "tgz");
        assert!(out.len() < tgz.len());
        let mut plain = Vec::new();
        flate2::read::MultiGzDecoder::new(&out[..]).read_to_end(&mut plain).unwrap();
        assert_eq!(plain, tar);
        assert_eq!(untar(&plain).len(), 3);

        let (ext, out, notes) = run("logs.tar.gz", tgz.clone(), &zstd_config()).unwrap();
        assert_eq!(ext, "tar.zst");
        assert_eq!(unzstd(&out), tar);
        assert!(notes.iter().any(|n| n.contains("converted gzip")));
        for name in ["logs.tgz", "logs.TAR.GZ", "logs.gz"] {
            let (ext, out, _) = run(name, tgz.clone(), &zstd_config()).unwrap();
            assert_eq!(ext, "tar.zst", "{name}");
            assert_eq!(unzstd(&out), tar);
        }
    }

    #[test]
    fn xz_and_zstd_are_reencoded_at_maximum() {
        let tar = corpus();
        let mut fast = xz_native::XzWriter::new(Vec::new(), 0).unwrap();
        fast.write_all(&tar).unwrap();
        let txz = fast.finish().unwrap();
        let (ext, out, _) = run("logs.tar.xz", txz.clone(), &ResolvedConfig::new()).unwrap();
        assert_eq!(ext, "xz");
        assert!(out.len() < txz.len());
        let mut plain = Vec::new();
        xz_reader(&out[..]).read_to_end(&mut plain).unwrap();
        assert_eq!(plain, tar);

        let zst = zstd::encode_all(&tar[..], 1).unwrap();
        let (ext, out, _) = run("logs.tar.zst", zst.clone(), &ResolvedConfig::new()).unwrap();
        assert_eq!(ext, "zst");
        assert!(out.len() < zst.len());
        assert_eq!(unzstd(&out), tar);

        let again = run("logs.tar.zst", out, &ResolvedConfig::new()).unwrap_err();
        assert!(matches!(again, CodecError::AlreadyOptimal(ref m) if m.contains("already")), "{again:?}");
    }

    #[test]
    fn traversal_and_absolute_entries_are_refused() {
        for name in ["../evil.txt", "a/../../evil.txt", "/etc/passwd", "C:/Windows/evil.dll", "a\\..\\..\\x"] {
            let mut header = ::tar::Header::new_gnu();
            header.set_size(4);
            header.set_entry_type(::tar::EntryType::Regular);
            let field = &mut header.as_old_mut().name;
            field.fill(0);
            field[..name.len()].copy_from_slice(name.as_bytes());
            header.set_cksum();
            let mut tar = header.as_bytes().to_vec();
            tar.extend_from_slice(&[b'x'; 4]);
            tar.resize(tar.len() + 508 + 1024, 0);
            let err = run("evil.tar", tar.clone(), &zstd_config()).unwrap_err();
            assert!(matches!(&err, CodecError::Unsupported(m) if m.contains("refusing")), "{name}: {err:?}");
            assert!(run("evil.tgz", gz(&tar), &ResolvedConfig::new()).is_err());
        }

        let mut builder = ::tar::Builder::new(Vec::new());
        let mut header = ::tar::Header::new_gnu();
        header.set_entry_type(::tar::EntryType::Link);
        header.set_size(0);
        builder.append_link(&mut header, "ok.txt", "../../outside").unwrap();
        let tar = builder.into_inner().unwrap();
        assert!(matches!(run("link.tar", tar, &zstd_config()), Err(CodecError::Unsupported(_))));
    }

    #[test]
    fn long_names_and_pax_are_understood() {
        let long = format!("{}/file.txt", "deep/".repeat(40));
        let mut builder = ::tar::Builder::new(Vec::new());
        let mut header = ::tar::Header::new_gnu();
        header.set_size(5);
        builder.append_data(&mut header, &long, &b"hello"[..]).unwrap();
        builder.append_pax_extensions([("comment", &b"lighter"[..])]).unwrap();
        let mut header = ::tar::Header::new_ustar();
        header.set_size(2);
        builder.append_data(&mut header, "after-pax.txt", &b"hi"[..]).unwrap();
        let tar = builder.into_inner().unwrap();
        let mut validator = TarValidator::default();
        validator.feed(&tar).unwrap();
        validator.finish().unwrap();
        assert_eq!(validator.entries, 2);

        let mut pax = Vec::new();
        let record = "path=../escape.txt\n";
        let len = record.len() + 3;
        pax.extend_from_slice(format!("{len} {record}").as_bytes());
        let mut builder = ::tar::Builder::new(Vec::new());
        let mut header = ::tar::Header::new_ustar();
        header.set_entry_type(::tar::EntryType::XHeader);
        header.set_size(pax.len() as u64);
        builder.append_data(&mut header, "PaxHeaders/x", &pax[..]).unwrap();
        let mut header = ::tar::Header::new_ustar();
        header.set_size(1);
        builder.append_data(&mut header, "innocent.txt", &b"x"[..]).unwrap();
        let tar = builder.into_inner().unwrap();
        assert!(matches!(run("pax.tar", tar, &zstd_config()), Err(CodecError::Unsupported(_))));
    }

    #[test]
    fn corrupt_and_truncated_archives() {
        let tar = corpus();
        let mut damaged = tar.clone();
        let second = memchr::memmem::find(&tar, b"dir/b.txt").unwrap();
        damaged[second + 101] ^= 0x41;
        assert!(matches!(run("x.tar", damaged, &zstd_config()), Err(CodecError::Corrupt(_))));
        assert!(matches!(run("x.tar", tar[..1000].to_vec(), &zstd_config()), Err(CodecError::Corrupt(_))));
        assert!(matches!(run("x.tgz", gz(&tar[..5000]), &ResolvedConfig::new()), Err(CodecError::Corrupt(_))));
        assert!(matches!(run("x.tar", b"hello world".to_vec(), &zstd_config()), Err(CodecError::Unsupported(_))));
    }

    #[test]
    fn bombs_are_refused() {
        let zeros = vec![0u8; 70 * MIB as usize];
        let tar = build_tar(&[("zeros.bin", &zeros)]);
        let bomb = zstd::encode_all(&tar[..], 3).unwrap();
        assert!(bomb.len() < 64 * 1024);
        let err = run("bomb.tar.zst", bomb, &ResolvedConfig::new()).unwrap_err();
        assert!(matches!(err, CodecError::LimitExceeded(_)), "{err:?}");
        let err = run("bomb.tgz", gz(&tar), &zstd_config()).unwrap_err();
        assert!(matches!(err, CodecError::LimitExceeded(_)), "{err:?}");
    }

    #[test]
    fn sniffing() {
        let tar = corpus();
        assert_eq!(sniff(&tar[..4096]), 120);
        assert_eq!(sniff(&gz(&tar)[..]), 210);
        assert_eq!(sniff(&gz(b"just text, not a tarball")[..]), 0);
        assert_eq!(sniff(&zstd::encode_all(&tar[..], 3).unwrap()), 210);
        assert_eq!(sniff(&zstd::encode_all(&b"plain words"[..], 3).unwrap()), 150);
        assert_eq!(sniff(b"plain text file"), 0);
    }

    #[test]
    fn non_tar_streams_are_recompressed() {
        let mut text = Vec::new();
        let mut state = 0x2545_F491u32;
        let actions = ["login", "upload", "resize", "download", "logout", "compress"];
        for _ in 0..8000 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let line =
                format!("user={} action={} latency={}ms\n", state % 701, actions[(state % 6) as usize], state % 997);
            text.extend_from_slice(line.as_bytes());
        }
        let zst = zstd::encode_all(&text[..], 1).unwrap();
        let (ext, out, _) = run("app.log.zst", zst.clone(), &zstd_config()).unwrap();
        assert_eq!(ext, "zst");
        assert!(out.len() < zst.len());
        assert_eq!(unzstd(&out), text);
    }

    #[test]
    fn cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let input = InputSource::from_bytes("x.tar", corpus(), dir.path());
        let err = TarCodec.compress(&input, &zstd_config(), &cancelled_sink()).unwrap_err();
        assert_eq!(err, CodecError::Cancelled);
    }

    #[test]
    fn numbers() {
        assert_eq!(parse_number(b"0000644\0").unwrap(), 0o644);
        assert_eq!(parse_number(b"   17 \0\0").unwrap(), 0o17);
        let mut big = [0u8; 12];
        big[0] = 0x80;
        big[11] = 1;
        big[10] = 2;
        assert_eq!(parse_number(&big).unwrap(), 0x201);
        assert!(parse_number(b"12a\0").is_err());
        assert!(parse_number(&[0xFF; 12]).is_err());
    }
}
