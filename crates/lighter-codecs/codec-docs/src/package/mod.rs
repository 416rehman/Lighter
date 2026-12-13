//! DOCX/PPTX/XLSX, ODT/ODS/ODP/ODG and EPUB: zip packages of XML parts and media.
//!
//! Every part is recompressed at maximum deflate (Zopfli within a time budget), media go through
//! the host's codecs in their own format (pictures shown far above the target resolution are
//! fitted to it by the images codec, stored pixel order and orientation tag kept), and under
//! `Strip` personal metadata is removed. XML is
//! never reformatted: only whole elements or attributes that carry no document semantics are cut.
//! The result is reopened and its relationships checked before it is returned.

mod epub;
mod odf;
mod opc;
mod placement;
pub(crate) mod zipio;

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::io;

use lighter_plugin_sdk::common::{Intensity, MetadataMode};
use lighter_plugin_sdk::host::EmbeddedResult;
use lighter_plugin_sdk::{CodecError, InputSource, OutputMeta, Preview, ProgressSink, ResolvedConfig};

use crate::deflate::{self, Budget, Framing};
use crate::embedded::{self, Changes, EmbeddedSettings};
use crate::imageutil::shown_dimensions;
use crate::limits::MAX_DOCUMENT_BYTES;
use crate::util::{Stage, check_cancel, part_extension};
use crate::{params, xml};

use opc::StripPlan;
use zipio::{Archive, DEFLATED, Entry, Payload, STORED, Writer};

/// Raster formats whose pixel size can be read and that Office/ODF scale by display size.
const RASTER: &[&str] = &["jpg", "jpeg", "jpe", "jfif", "png", "gif", "bmp", "tif", "tiff", "webp"];
/// Media the host may recompress in place (same format).
const MEDIA: &[&str] = &[
    "jpg", "jpeg", "jpe", "jfif", "png", "gif", "bmp", "tif", "tiff", "webp", "mp4", "m4v", "mov", "avi", "wmv", "mpg",
    "mpeg", "webm", "mkv", "mp3", "m4a", "wav", "wma", "aac", "ogg", "oga", "flac", "opus",
];
/// Formats that are already entropy-coded; deflating them again wastes time for nothing.
const PRECOMPRESSED: &[&str] = &[
    "jpg", "jpeg", "jpe", "jfif", "png", "gif", "webp", "mp4", "m4v", "mov", "wmv", "mpg", "mpeg", "webm", "mkv",
    "mp3", "m4a", "wma", "aac", "ogg", "oga", "flac", "opus", "zip", "gz", "jxl", "avif", "heic", "wdp", "jxr",
];

/// Target-size attempts after the first: (quality, DPI factor).
const ATTEMPTS: &[(f64, f64)] = &[(70.0, 1.0), (55.0, 0.75), (40.0, 0.5)];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    Ooxml,
    Odf,
    Epub,
}

impl Family {
    fn default_extension(self) -> &'static str {
        match self {
            Family::Ooxml => "docx",
            Family::Odf => "odt",
            Family::Epub => "epub",
        }
    }
}

/// Decompressed parts, read at most once each while they are cached.
struct Parts<'a> {
    archive: &'a Archive<'a>,
    names: Vec<String>,
    index: HashMap<String, usize>,
    cache: RefCell<HashMap<usize, Vec<u8>>>,
    cached_bytes: RefCell<usize>,
}

/// Parts larger than this, or beyond this total, are inflated again when needed.
const CACHE_ENTRY_MAX: usize = 64 << 20;
const CACHE_TOTAL_MAX: usize = 256 << 20;

impl<'a> Parts<'a> {
    fn new(archive: &'a Archive<'a>) -> Self {
        let names: Vec<String> = archive.entries.iter().map(|e| e.name.clone()).collect();
        let index = names.iter().enumerate().map(|(i, n)| (n.to_ascii_lowercase(), i)).collect();
        Self { archive, names, index, cache: RefCell::default(), cached_bytes: RefCell::new(0) }
    }

    fn find(&self, name: &str) -> Option<usize> {
        self.index.get(&name.to_ascii_lowercase()).copied()
    }

    fn read_index(&self, i: usize) -> Result<Vec<u8>, CodecError> {
        if let Some(data) = self.cache.borrow().get(&i) {
            return Ok(data.clone());
        }
        let data = self.archive.read(i)?;
        let mut total = self.cached_bytes.borrow_mut();
        if data.len() <= CACHE_ENTRY_MAX && *total + data.len() <= CACHE_TOTAL_MAX {
            *total += data.len();
            self.cache.borrow_mut().insert(i, data.clone());
        }
        Ok(data)
    }

    /// The part's bytes, leaving the cache (for the final pass, which reads each part once).
    fn take_index(&self, i: usize) -> Result<Vec<u8>, CodecError> {
        match self.cache.borrow_mut().remove(&i) {
            Some(data) => {
                *self.cached_bytes.borrow_mut() -= data.len();
                Ok(data)
            }
            None => self.archive.read(i),
        }
    }

    fn read(&self, name: &str) -> Option<Vec<u8>> {
        let i = self.find(name)?;
        if self.archive.entries[i].is_dir() {
            return None;
        }
        self.read_index(i).ok()
    }
}

fn detect(parts: &Parts<'_>) -> Result<Family, CodecError> {
    if let Some(mime) = parts.read("mimetype") {
        let mime = String::from_utf8_lossy(&mime);
        let mime = mime.trim();
        if mime == "application/epub+zip" {
            return Ok(Family::Epub);
        }
        if mime.starts_with("application/vnd.oasis.opendocument.") {
            return Ok(Family::Odf);
        }
    }
    if parts.find(opc::CONTENT_TYPES).is_some() {
        return Ok(Family::Ooxml);
    }
    if parts.find(epub::CONTAINER).is_some() {
        return Ok(Family::Epub);
    }
    if parts.find(odf::MANIFEST).is_some() {
        return Ok(Family::Odf);
    }
    Err(CodecError::Unsupported("this ZIP archive is not an Office, OpenDocument or EPUB document".into()))
}

/// Signed or encrypted packages may only be repacked losslessly: any change to a part's bytes
/// would invalidate the signature, and encrypted parts cannot be edited.
fn protection(family: Family, parts: &Parts<'_>) -> Option<&'static str> {
    let any = |prefixes: &[&str]| {
        parts.names.iter().any(|n| prefixes.iter().any(|p| n.len() >= p.len() && n[..p.len()].eq_ignore_ascii_case(p)))
    };
    match family {
        Family::Ooxml if any(&["_xmlsignatures/"]) => Some("digitally signed"),
        Family::Odf if any(&["META-INF/documentsignatures.xml", "META-INF/macrosignatures.xml"]) => {
            Some("digitally signed")
        }
        Family::Odf
            if parts.read(odf::MANIFEST).is_some_and(|m| crate::sniff::memfind(&m, b"encryption-data").is_some()) =>
        {
            Some("password-protected")
        }
        Family::Epub if any(&["META-INF/signatures.xml"]) => Some("digitally signed"),
        Family::Epub if any(&["META-INF/encryption.xml", "META-INF/rights.xml"]) => Some("encrypted"),
        _ => None,
    }
}

fn dangling(family: Family, parts: &Parts<'_>) -> BTreeSet<String> {
    let read = |n: &str| parts.read(n);
    match family {
        Family::Ooxml => opc::dangling(&parts.names, &read),
        Family::Odf => odf::dangling(&parts.names, &read),
        Family::Epub => epub::dangling(&parts.names, &read),
    }
}

fn page_info(family: Family, parts: &Parts<'_>) -> Option<(f32, f32, u32)> {
    let read = |n: &str| parts.read(n);
    match family {
        Family::Ooxml => opc::page_info(&parts.names, &read),
        Family::Odf => odf::page_info(&parts.names, &read),
        Family::Epub => epub::page_info(&read),
    }
}

/// Bytes for one output entry.
enum Data {
    /// The input's compressed bytes, unchanged.
    Original,
    Owned {
        method: u16,
        crc32: u32,
        size: u64,
        bytes: Vec<u8>,
    },
}

impl Data {
    fn len(&self, entry: &Entry) -> usize {
        match self {
            Data::Original => entry.data.len(),
            Data::Owned { bytes, .. } => bytes.len(),
        }
    }
}

/// Smallest encoding of `content`: stored, or deflated when that is smaller.
fn encode(content: Vec<u8>, try_deflate: bool, budget: &mut Budget) -> Data {
    let crc32 = deflate::crc32(&content);
    let size = content.len() as u64;
    if try_deflate && !content.is_empty() {
        let deflated = deflate::compress(&content, Framing::Raw, budget);
        if deflated.len() < content.len() {
            return Data::Owned { method: DEFLATED, crc32, size, bytes: deflated };
        }
    }
    Data::Owned { method: STORED, crc32, size, bytes: content }
}

/// Per-entry decision made once per document.
enum Plan {
    Drop,
    Fixed(Data),
    Media,
}

struct Job<'a> {
    family: Family,
    parts: &'a Parts<'a>,
    settings: EmbeddedSettings,
    sizes: placement::Sizes,
    dpi: f64,
    edit_media: bool,
}

pub(crate) fn compress(
    input: &InputSource,
    config: &ResolvedConfig,
    sink: &dyn ProgressSink,
) -> Result<OutputMeta, CodecError> {
    check_cancel(sink)?;
    let bytes = input.read_all(MAX_DOCUMENT_BYTES).map_err(|e| match e.kind() {
        io::ErrorKind::OutOfMemory => CodecError::LimitExceeded(e.to_string()),
        _ => CodecError::Io(e.to_string()),
    })?;
    sink.progress(1);
    let archive = Archive::parse(&bytes)?;
    let parts = Parts::new(&archive);
    let family = detect(&parts)?;
    // Headless sessions (no `__preview_px`) skip previews entirely.
    if config.preview_long_edge().is_some()
        && let Some((width_pt, height_pt, pages)) = page_info(family, &parts)
    {
        sink.preview(Preview::PageAspect { width_pt, height_pt, pages });
    }
    let input_dangling = dangling(family, &parts);
    let protected = protection(family, &parts);
    let mut notes = Vec::new();
    if let Some(why) = protected {
        notes.push(format!("{why}: contents left unchanged, repacked losslessly"));
    }

    let intensity = config.intensity();
    let strip = if config.metadata() == MetadataMode::Strip && protected.is_none() {
        plan_strip(family, &parts)
    } else {
        StripPlan::default()
    };
    let edit_media = protected.is_none();
    let is_media = |n: &str| RASTER.contains(&part_extension(n).as_str());
    let sizes = if edit_media && intensity != Intensity::Lossless {
        let read = |n: &str| parts.read(n);
        match family {
            Family::Ooxml => placement::ooxml(&parts.names, &read, &is_media),
            Family::Odf => placement::odf(&parts.names, &read, &is_media),
            Family::Epub => placement::Sizes::new(),
        }
    } else {
        placement::Sizes::new()
    };
    check_cancel(sink)?;

    let job = Job {
        family,
        parts: &parts,
        settings: EmbeddedSettings::from_config(config),
        sizes,
        dpi: params::dpi(config),
        edit_media,
    };
    let order = output_order(family, &archive);
    let mut budget = Budget::new();
    let plans = plan_entries(&job, &strip, &order, &mut budget, sink)?;

    let target = config.target_bytes().or(config.max_size());
    let lossy = intensity != Intensity::Lossless;
    let has_media = plans.iter().any(|p| matches!(p, Plan::Media));
    let mut best: Option<Vec<u8>> = None;
    let attempts: Vec<Option<(f64, f64)>> = std::iter::once(None)
        .chain(ATTEMPTS.iter().copied().map(Some).filter(|_| target.is_some() && lossy && has_media))
        .collect();
    for (n, attempt) in attempts.iter().enumerate() {
        let from = 55 + (40 * n / attempts.len()) as u8;
        let to = 55 + (40 * (n + 1) / attempts.len()) as u8;
        let mut retry_budget = Budget::none();
        let budget = if n == 0 { &mut budget } else { &mut retry_budget };
        let media = media_payloads(&job, &plans, *attempt, budget, &Stage::new(sink, from, to), sink)?;
        let out = assemble(&archive, &order, &plans, &media);
        if best.as_ref().is_none_or(|b| out.len() < b.len()) {
            best = Some(out);
        }
        if target.is_none_or(|t| best.as_ref().is_some_and(|b| b.len() as u64 <= t)) {
            break;
        }
    }
    let out = best.unwrap_or_default();
    if let Some(t) = target
        && out.len() as u64 > t
    {
        notes.push("target not reachable".into());
    }
    sink.progress(96);
    validate(&out, family, &input_dangling)?;
    sink.progress(100);

    let ext = match input.extension() {
        e if e.is_empty() => family.default_extension().to_owned(),
        e => e.to_ascii_lowercase(),
    };
    let mut meta = OutputMeta::bytes(out, ext);
    meta.notes = notes;
    Ok(meta)
}

fn plan_strip(family: Family, parts: &Parts<'_>) -> StripPlan {
    let read = |n: &str| parts.read(n);
    let mut plan = match family {
        Family::Ooxml => opc::plan_strip(&parts.names, &read),
        Family::Odf => odf::plan_strip(&parts.names, &read),
        Family::Epub => epub::plan_strip(&parts.names, &read),
    };
    // An edit that does not leave well-formed XML is dropped; the part stays as it was.
    plan.replace.retain(|name, data| {
        let ok = xml::parse(data).is_ok();
        if !ok {
            tracing::warn!(part = name.as_str(), "metadata edit skipped: result is not well-formed");
        }
        ok
    });
    plan
}

/// Input order, except that ODF and EPUB require the `mimetype` entry first.
fn output_order(family: Family, archive: &Archive<'_>) -> Vec<usize> {
    let mut order: Vec<usize> = (0..archive.entries.len()).collect();
    if family != Family::Ooxml
        && let Some(pos) = archive.entries.iter().position(|e| e.name == "mimetype")
    {
        order.remove(pos);
        order.insert(0, pos);
    }
    order
}

fn plan_entries(
    job: &Job<'_>,
    strip: &StripPlan,
    order: &[usize],
    budget: &mut Budget,
    sink: &dyn ProgressSink,
) -> Result<Vec<Plan>, CodecError> {
    let archive = job.parts.archive;
    let stage = Stage::new(sink, 5, 55);
    let total: u64 = archive.entries.iter().map(|e| e.size).sum::<u64>().max(1);
    let mut done = 0u64;
    let mut plans: Vec<Plan> = (0..archive.entries.len()).map(|_| Plan::Drop).collect();
    // Largest first, so the Zopfli budget goes where it saves the most bytes.
    let mut by_size = order.to_vec();
    by_size.sort_by_key(|&i| std::cmp::Reverse(archive.entries[i].size));
    for i in by_size {
        check_cancel(sink)?;
        let entry = &archive.entries[i];
        let lower = entry.name.to_ascii_lowercase();
        let ext = part_extension(&lower);
        plans[i] = if strip.drop.contains(&lower) {
            Plan::Drop
        } else if entry.is_dir() {
            Plan::Fixed(Data::Owned { method: STORED, crc32: 0, size: 0, bytes: Vec::new() })
        } else if job.family != Family::Ooxml && entry.name == "mimetype" {
            // Readers find the type at a fixed offset, so it is stored and carries no extra field.
            Plan::Fixed(encode(job.parts.take_index(i)?, false, budget))
        } else if let Some(content) = strip.replace.get(&lower) {
            Plan::Fixed(smallest(entry, encode(content.clone(), true, budget)))
        } else if job.edit_media && MEDIA.contains(&ext.as_str()) {
            Plan::Media
        } else {
            let content = job.parts.take_index(i)?;
            Plan::Fixed(smallest(entry, encode(content, !PRECOMPRESSED.contains(&ext.as_str()), budget)))
        };
        done += entry.size;
        stage.report(done, total);
    }
    Ok(plans)
}

/// The new encoding unless the original bytes (same content) are no larger.
fn smallest(entry: &Entry, data: Data) -> Data {
    let unchanged_content = match &data {
        Data::Owned { crc32, size, .. } => *crc32 == entry.crc32 && *size == entry.size,
        Data::Original => true,
    };
    if unchanged_content && entry.data.len() <= data.len(entry) && entry.flags & 0x0008 == 0 {
        Data::Original
    } else {
        data
    }
}

fn media_payloads(
    job: &Job<'_>,
    plans: &[Plan],
    attempt: Option<(f64, f64)>,
    budget: &mut Budget,
    stage: &Stage<'_>,
    sink: &dyn ProgressSink,
) -> Result<HashMap<usize, Data>, CodecError> {
    let archive = job.parts.archive;
    let media: Vec<usize> =
        plans.iter().enumerate().filter(|(_, p)| matches!(p, Plan::Media)).map(|(i, _)| i).collect();
    let total: u64 = media.iter().map(|&i| archive.entries[i].size).sum::<u64>().max(1);
    let mut done = 0u64;
    let mut settings = job.settings;
    let mut dpi = job.dpi;
    if let Some((quality, factor)) = attempt {
        settings.quality = Some(settings.quality.map_or(quality, |q| q.min(quality)));
        dpi *= factor;
    }
    let config = settings.config();
    let mut out = HashMap::with_capacity(media.len());
    for i in media {
        check_cancel(sink)?;
        let entry = &archive.entries[i];
        let data = archive.read(i)?;
        let ext = part_extension(&entry.name);
        let shown = RASTER.contains(&ext.as_str()).then(|| shown_dimensions(&data)).flatten();
        let bound = match (shown, job.sizes.get(&entry.name.to_ascii_lowercase())) {
            (Some(px), Some(Some(inches))) if settings.intensity != Intensity::Lossless => {
                placement::scale_for(px, *inches, dpi).map(|s| placement::scaled(px, s))
            }
            _ => None,
        };
        let changes = Changes { max_dimensions: bound, ..Changes::default() };
        let replacement = embedded::compress(&data, &entry.name, &config, changes, sink)?
            .filter(|r| embedded::same_format(&r.extension, &ext) && fits_layout(r, shown, bound))
            .map(|r| r.data);
        let payload = match replacement {
            Some(r) => smallest(entry, encode(r, !PRECOMPRESSED.contains(&ext.as_str()), budget)),
            None if PRECOMPRESSED.contains(&ext.as_str()) => smallest(entry, encode(data, false, budget)),
            None => smallest(entry, encode(data, true, budget)),
        };
        out.insert(i, payload);
        done += entry.size;
        stage.report(done, total);
    }
    Ok(out)
}

/// Whether a picture's replacement has a size its layout allows: inside `bound` when it was
/// resampled, otherwise the size it had. Media that are not measured pictures always fit.
fn fits_layout(result: &EmbeddedResult, shown: Option<(u32, u32)>, bound: Option<(u32, u32)>) -> bool {
    let Some(shown) = shown else { return true };
    match (result.width.zip(result.height), bound) {
        (Some((w, h)), Some((max_w, max_h))) => w <= max_w && h <= max_h,
        (Some(size), None) => size == shown,
        (None, _) => false,
    }
}

fn assemble(archive: &Archive<'_>, order: &[usize], plans: &[Plan], media: &HashMap<usize, Data>) -> Vec<u8> {
    let mut w = Writer::new(archive.bytes.len());
    for &i in order {
        let entry = &archive.entries[i];
        let data = match &plans[i] {
            Plan::Drop => continue,
            Plan::Fixed(d) => d,
            Plan::Media => match media.get(&i) {
                Some(d) => d,
                None => &Data::Original,
            },
        };
        let bare = entry.name == "mimetype" && i == order[0];
        let payload = match data {
            Data::Original => {
                Payload { method: entry.method, crc32: entry.crc32, size: entry.size, compressed: archive.raw(i) }
            }
            Data::Owned { method, crc32, size, bytes } => {
                Payload { method: *method, crc32: *crc32, size: *size, compressed: bytes }
            }
        };
        w.add(entry, &payload, bare);
    }
    w.finish(&archive.comment)
}

/// Reopens the output, inflates every deflated entry (checking CRCs) and requires that no
/// reference broke that was intact in the input.
fn validate(out: &[u8], family: Family, input_dangling: &BTreeSet<String>) -> Result<(), CodecError> {
    let fail = |why: String| CodecError::Other(format!("repacked document failed validation: {why}"));
    let archive = Archive::parse(out).map_err(|e| fail(e.to_string()))?;
    for (i, e) in archive.entries.iter().enumerate() {
        if e.method == DEFLATED {
            archive.read(i).map_err(|err| fail(err.to_string()))?;
        }
    }
    if family != Family::Ooxml && archive.entries.first().is_some_and(|e| e.name == "mimetype" && e.method != STORED) {
        return Err(fail("mimetype is not stored".into()));
    }
    let parts = Parts::new(&archive);
    let broken: Vec<String> = dangling(family, &parts).difference(input_dangling).cloned().collect();
    if broken.is_empty() { Ok(()) } else { Err(fail(broken.join("; "))) }
}

/// Lowercase part names present in a package (for tests and diagnostics).
#[cfg(test)]
fn names(out: &[u8]) -> std::collections::HashSet<String> {
    Archive::parse(out).map(|a| a.entries.iter().map(|e| e.name.to_ascii_lowercase()).collect()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use lighter_plugin_sdk::common::{self, reserved};
    use lighter_plugin_sdk::{NullSink, ParamValue};

    const CT: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="png" ContentType="image/png"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/><Override PartName="/docProps/core.xml" ContentType="application/vnd.openxmlformats-package.core-properties+xml"/><Override PartName="/docProps/thumbnail.jpeg" ContentType="image/jpeg"/></Types>"#;
    const ROOT_RELS: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId3" Type="http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties" Target="docProps/core.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/package/2006/relationships/metadata/thumbnail" Target="docProps/thumbnail.jpeg"/><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#;
    const CORE: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties" xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>Quarterly report</dc:title><dc:creator>Ann Example</dc:creator><cp:lastModifiedBy>Bo Example</cp:lastModifiedBy></cp:coreProperties>"#;

    fn docx() -> Vec<u8> {
        let body = "<w:p><w:r><w:t>Hello world, this paragraph repeats. </w:t></w:r></w:p>".repeat(200);
        let doc = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>{body}<w:sectPr><w:pgSz w:w="11906" w:h="16838"/></w:sectPr></w:body></w:document>"#
        );
        zipio::tests::build(&[
            (opc::CONTENT_TYPES, CT.as_bytes(), true),
            ("_rels/.rels", ROOT_RELS.as_bytes(), true),
            ("docProps/core.xml", CORE.as_bytes(), true),
            ("docProps/thumbnail.jpeg", &[0xFF, 0xD8, 0xFF, 0xD9], false),
            ("word/document.xml", doc.as_bytes(), true),
        ])
    }

    fn run(data: Vec<u8>, config: &ResolvedConfig) -> Result<OutputMeta, CodecError> {
        let dir = tempfile::tempdir().unwrap();
        let input = InputSource::from_bytes("report.docx", data, dir.path());
        compress(&input, config, &NullSink)
    }

    fn bytes(meta: &OutputMeta) -> &[u8] {
        match &meta.data {
            lighter_plugin_sdk::OutputData::Bytes(b) => b,
            lighter_plugin_sdk::OutputData::File(_) => panic!("expected bytes"),
        }
    }

    #[test]
    fn docx_strip_and_repack() {
        let input = docx();
        let out = run(input.clone(), &ResolvedConfig::new()).unwrap();
        let out = bytes(&out);
        assert!(out.len() < input.len(), "{} >= {}", out.len(), input.len());
        let a = Archive::parse(out).unwrap();
        let n = names(out);
        assert!(!n.contains("docprops/thumbnail.jpeg"));
        let core = String::from_utf8(a.read(a.index_of("docProps/core.xml").unwrap()).unwrap()).unwrap();
        assert!(core.contains("Quarterly report") && !core.contains("Ann") && !core.contains("Bo Example"));
        let rels = String::from_utf8(a.read(a.index_of("_rels/.rels").unwrap()).unwrap()).unwrap();
        assert!(!rels.contains("thumbnail") && rels.contains("officeDocument"));
        let ct = String::from_utf8(a.read(a.index_of(opc::CONTENT_TYPES).unwrap()).unwrap()).unwrap();
        assert!(!ct.contains("thumbnail"));
        assert_eq!(a.entries[0].name, opc::CONTENT_TYPES, "order preserved");
    }

    #[test]
    fn keep_metadata_leaves_parts() {
        let config = ResolvedConfig::new().with(common::METADATA.key, ParamValue::Enum(1));
        let out = run(docx(), &config).unwrap();
        let n = names(bytes(&out));
        assert!(n.contains("docprops/thumbnail.jpeg"));
        let a = Archive::parse(bytes(&out)).unwrap();
        let core = a.read(a.index_of("docProps/core.xml").unwrap()).unwrap();
        assert_eq!(core, CORE.as_bytes());
    }

    #[test]
    fn signed_package_is_only_repacked() {
        let mut entries: Vec<(&str, Vec<u8>, bool)> = Vec::new();
        let base = docx();
        let a = Archive::parse(&base).unwrap();
        for (i, e) in a.entries.iter().enumerate() {
            entries.push((Box::leak(e.name.clone().into_boxed_str()), a.read(i).unwrap(), true));
        }
        entries.push(("_xmlsignatures/sig1.xml", b"<Signature/>".to_vec(), true));
        let refs: Vec<(&str, &[u8], bool)> = entries.iter().map(|(n, d, c)| (*n, d.as_slice(), *c)).collect();
        let out = run(zipio::tests::build(&refs), &ResolvedConfig::new()).unwrap();
        assert!(out.notes.iter().any(|n| n.contains("signed")));
        let o = Archive::parse(bytes(&out)).unwrap();
        for (i, e) in o.entries.iter().enumerate() {
            let src = a.index_of(&e.name).map(|j| a.read(j).unwrap());
            if let Some(src) = src {
                assert_eq!(o.read(i).unwrap(), src, "{} changed", e.name);
            }
        }
    }

    #[test]
    fn odf_mimetype_moves_first_and_stays_stored() {
        let manifest = br#"<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0"><manifest:file-entry manifest:full-path="/" manifest:media-type="application/vnd.oasis.opendocument.text"/><manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/></manifest:manifest>"#;
        let content = "<office:document-content><office:body><text:p>text text text text</text:p></office:body></office:document-content>";
        let zip = zipio::tests::build(&[
            ("content.xml", content.as_bytes(), false),
            ("mimetype", b"application/vnd.oasis.opendocument.text", true),
            (odf::MANIFEST, manifest, false),
        ]);
        let out = run(zip, &ResolvedConfig::new()).unwrap();
        let a = Archive::parse(bytes(&out)).unwrap();
        assert_eq!(a.entries[0].name, "mimetype");
        assert_eq!(a.entries[0].method, STORED);
        assert!(a.entries[0].local_extra.is_empty());
        assert_eq!(&bytes(&out)[30..38], b"mimetype");
    }

    #[test]
    fn rejects_non_documents_and_hostile_archives() {
        let plain = zipio::tests::build(&[("readme.txt", b"hello", false)]);
        assert_eq!(run(plain, &ResolvedConfig::new()).unwrap_err().kind(), "Unsupported");
        let traversal =
            zipio::tests::build(&[(opc::CONTENT_TYPES, CT.as_bytes(), false), ("../../evil.dll", b"MZ", false)]);
        assert_eq!(run(traversal, &ResolvedConfig::new()).unwrap_err().kind(), "Corrupt");
        assert!(run(b"PK\x03\x04garbage".to_vec(), &ResolvedConfig::new()).is_err());
        let target = ResolvedConfig::new().with(reserved::TARGET_BYTES, ParamValue::ByteSize(Some(10)));
        let out = run(docx(), &target).unwrap();
        assert!(out.notes.iter().any(|n| n == "target not reachable"));
    }
}
