//! Raster images: resampling to the target resolution where every placement is known,
//! re-encoding photographs as DCT and everything else as predicted Flate, and keeping soft masks
//! in step with their images. JBIG2, JPEG 2000, CCITT and stencil masks are left to the
//! lossless stream stage.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use lighter_plugin_sdk::common::Intensity;
use lighter_plugin_sdk::{CodecError, ProgressSink};
use lopdf::{Dictionary, Document, Object, ObjectId, Stream};

use super::analyze::{Analysis, number};
use super::filters::{self, Chain, Filter, resolve};
use super::streams;
use crate::deflate::{self, Budget, Framing};
use crate::embedded::{self, Changes, EmbeddedSettings};
use crate::imageutil::{self, Raster, decode_jpeg, downsample, is_photographic, jpeg_info};
use crate::limits::MAX_IMAGE_BYTES;
use crate::util::{Stage, check_cancel};

/// How far (in percent) a fast deflate must rank one form of an image's samples ahead of the
/// other before only that form is deflated at full strength; closer calls encode both. Level 9's
/// longer match search helps plain samples much more than predicted ones (a screenshot's plain
/// samples shrank by a fifth from level 6 to 9), so prediction must win the fast round clearly.
const PLAIN_WINS_PERCENT: usize = 3;
const PREDICTED_WINS_PERCENT: usize = 30;

/// Settings for one pass over the images.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Settings {
    pub intensity: Intensity,
    pub dpi: f64,
    pub embedded: EmbeddedSettings,
}

impl Settings {
    fn lossy(&self) -> bool {
        self.intensity != Intensity::Lossless
    }

    /// Quality for the built-in JPEG encoder when the images codec does not supply one.
    fn jpeg_quality(&self) -> u8 {
        match self.embedded.quality {
            Some(q) => q.round().clamp(1.0, 100.0) as u8,
            None if self.intensity == Intensity::Aggressive => 70,
            None => 82,
        }
    }
}

/// The images this stage owns: drawable images and their exclusively owned soft masks.
#[derive(Debug, Default, Clone)]
pub(crate) struct Candidates {
    pub images: Vec<ObjectId>,
    /// Soft mask → the one image using it.
    pub smasks: HashMap<ObjectId, ObjectId>,
}

impl Candidates {
    pub(crate) fn handled(&self) -> HashSet<ObjectId> {
        self.images.iter().copied().chain(self.smasks.keys().copied()).collect()
    }
}

fn is_image(dict: &Dictionary) -> bool {
    dict.get(b"Subtype").and_then(Object::as_name).is_ok_and(|s| s == b"Image")
}

/// Generic filters, optionally ending in one DCT filter.
fn supported(chain: &Chain) -> bool {
    let k = chain.generic_prefix();
    matches!(&chain.filters[k..], [] | [Filter::Dct])
}

pub(crate) fn candidates(doc: &Document, analysis: &Analysis) -> Candidates {
    let mut masks: HashSet<ObjectId> = HashSet::new();
    for o in doc.objects.values() {
        if let Object::Stream(s) = o
            && is_image(&s.dict)
        {
            for key in [b"SMask".as_slice(), b"Mask"] {
                if let Ok(Object::Reference(m)) = s.dict.get(key) {
                    masks.insert(*m);
                }
            }
        }
    }
    let mut out = Candidates::default();
    for (id, o) in &doc.objects {
        let Object::Stream(s) = o else { continue };
        // Data in an external file (`/F`) is not the document's to change.
        if !is_image(&s.dict) || masks.contains(id) || s.dict.has(b"F") {
            continue;
        }
        if s.dict.get(b"ImageMask").and_then(Object::as_bool).unwrap_or(false) {
            continue;
        }
        if !filters::chain(doc, &s.dict).is_some_and(|c| supported(&c)) {
            continue;
        }
        out.images.push(*id);
        if let Ok(Object::Reference(m)) = s.dict.get(b"SMask")
            && analysis.referrers.get(m).is_some_and(|r| r.len() == 1)
            && let Some(Object::Stream(ms)) = doc.objects.get(m)
            && filters::chain(doc, &ms.dict).is_some_and(|c| c.generic_prefix() == c.filters.len())
        {
            out.smasks.insert(*m, *id);
        }
    }
    out.images.sort_unstable();
    out
}

#[derive(Debug, Clone)]
enum Cs {
    Gray,
    Rgb,
    Cmyk,
    /// Other spaces: component count and whether DCT may encode them.
    Other {
        n: usize,
        dct: bool,
    },
    Indexed {
        base: Box<Cs>,
        base_obj: Object,
        hival: usize,
        palette: Vec<u8>,
    },
}

impl Cs {
    fn components(&self) -> usize {
        match self {
            Cs::Gray => 1,
            Cs::Rgb => 3,
            Cs::Cmyk => 4,
            Cs::Other { n, .. } => *n,
            Cs::Indexed { .. } => 1,
        }
    }

    fn dct_ok(&self) -> bool {
        match self {
            Cs::Gray | Cs::Rgb | Cs::Cmyk => true,
            Cs::Other { dct, .. } => *dct,
            Cs::Indexed { .. } => false,
        }
    }
}

fn colour_space(doc: &Document, o: &Object, depth: usize) -> Option<Cs> {
    if depth > 4 {
        return None;
    }
    match resolve(doc, o) {
        Object::Name(n) => match n.as_slice() {
            b"DeviceGray" | b"G" | b"CalGray" => Some(Cs::Gray),
            b"DeviceRGB" | b"RGB" | b"CalRGB" => Some(Cs::Rgb),
            b"DeviceCMYK" | b"CMYK" => Some(Cs::Cmyk),
            _ => None,
        },
        Object::Array(a) => {
            let family = resolve(doc, a.first()?).as_name().ok()?;
            match family {
                b"CalGray" => Some(Cs::Gray),
                b"CalRGB" => Some(Cs::Rgb),
                b"Lab" => Some(Cs::Other { n: 3, dct: false }),
                b"ICCBased" => {
                    let s = resolve(doc, a.get(1)?).as_stream().ok()?;
                    match s.dict.get(b"N").ok().and_then(|n| number(doc, n))? as i64 {
                        1 => Some(Cs::Other { n: 1, dct: true }),
                        3 => Some(Cs::Other { n: 3, dct: true }),
                        4 => Some(Cs::Other { n: 4, dct: true }),
                        _ => None,
                    }
                }
                b"Separation" => Some(Cs::Other { n: 1, dct: false }),
                b"DeviceN" => {
                    let names = resolve(doc, a.get(1)?).as_array().ok()?;
                    (1..=32).contains(&names.len()).then(|| Cs::Other { n: names.len(), dct: false })
                }
                b"Indexed" | b"I" => {
                    let base = colour_space(doc, a.get(1)?, depth + 1)?;
                    if matches!(base, Cs::Indexed { .. }) {
                        return None;
                    }
                    let hival = number(doc, a.get(2)?)?;
                    if !(0.0..=255.0).contains(&hival) {
                        return None;
                    }
                    let palette = match resolve(doc, a.get(3)?) {
                        Object::String(s, _) => s.clone(),
                        Object::Stream(s) => {
                            let chain = filters::chain(doc, &s.dict)?;
                            filters::decode_all(&s.content, &chain, 1 << 16).ok()?
                        }
                        _ => return None,
                    };
                    Some(Cs::Indexed {
                        base: Box::new(base),
                        base_obj: a.get(1)?.clone(),
                        hival: hival as usize,
                        palette,
                    })
                }
                _ => None,
            }
        }
        _ => None,
    }
}

struct Info {
    width: u32,
    height: u32,
    bpc: usize,
    cs: Cs,
    /// `/Decode` is absent or the default.
    default_decode: bool,
    colour_key: bool,
    matte: bool,
}

fn info(doc: &Document, dict: &Dictionary, dct: bool) -> Option<Info> {
    let int = |k: &[u8]| dict.get(k).ok().and_then(|v| number(doc, v)).filter(|v| v.fract() == 0.0);
    let width = int(b"Width").filter(|w| *w >= 1.0 && *w <= 65_535.0)? as u32;
    let height = int(b"Height").filter(|h| *h >= 1.0 && *h <= 65_535.0)? as u32;
    let bpc = match int(b"BitsPerComponent") {
        Some(b) => b as usize,
        None if dct => 8,
        None => return None,
    };
    if !matches!(bpc, 1 | 2 | 4 | 8 | 16) {
        return None;
    }
    let cs = colour_space(doc, dict.get(b"ColorSpace").ok()?, 0)?;
    let default_decode = match dict.get(b"Decode").map(|d| resolve(doc, d)) {
        Err(_) | Ok(Object::Null) => true,
        Ok(Object::Array(a)) => {
            let max = match &cs {
                Cs::Indexed { .. } => ((1u32 << bpc) - 1) as f64,
                _ => 1.0,
            };
            a.len() == cs.components() * 2
                && a.chunks(2).all(|p| number(doc, &p[0]) == Some(0.0) && number(doc, &p[1]) == Some(max))
        }
        Ok(_) => return None,
    };
    let colour_key = matches!(dict.get(b"Mask").map(|m| resolve(doc, m)), Ok(Object::Array(_)));
    let matte = match dict.get(b"SMask") {
        Ok(Object::Reference(m)) => {
            doc.objects.get(m).and_then(|o| o.as_stream().ok()).is_some_and(|s| s.dict.has(b"Matte"))
        }
        _ => false,
    };
    let pixels_ok =
        imageutil::within_limits(u64::from(width), u64::from(height), (cs.components() * bpc.max(8) / 8) as f64);
    pixels_ok.then_some(Info { width, height, bpc, cs, default_decode, colour_key, matte })
}

/// Target pixel size for an image drawn at most `extent` points large.
fn target(width: u32, height: u32, extent: (f64, f64), dpi: f64) -> (u32, u32) {
    let eff_x = f64::from(width) / (extent.0 / 72.0);
    let eff_y = f64::from(height) / (extent.1 / 72.0);
    if !(eff_x.is_finite() && eff_y.is_finite()) || eff_x.min(eff_y) <= dpi * 1.5 {
        return (width, height);
    }
    let w = (f64::from(width) * dpi / eff_x).round().clamp(1.0, f64::from(width)) as u32;
    let h = (f64::from(height) * dpi / eff_y).round().clamp(1.0, f64::from(height)) as u32;
    (w, h)
}

/// A new image stream.
struct Encoded {
    dict: Dictionary,
    content: Vec<u8>,
}

/// What one pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Report {
    pub resampled: usize,
    pub to_jpeg: usize,
    pub recompressed: usize,
}

/// Processes every candidate in place.
pub(crate) fn run(
    doc: &mut Document,
    candidates: &Candidates,
    analysis: &Analysis,
    settings: &Settings,
    budget: &mut Budget,
    stage: &Stage<'_>,
    sink: &dyn ProgressSink,
) -> Result<Report, CodecError> {
    let mut report = Report::default();
    let parents_of: HashMap<ObjectId, ObjectId> = candidates.smasks.iter().map(|(m, p)| (*p, *m)).collect();
    let total = candidates.images.len() as u64;
    for (n, &id) in candidates.images.iter().enumerate() {
        check_cancel(sink)?;
        let smask = parents_of.get(&id).copied();
        let display = analysis.display(id);
        let (image, mask) = process(doc, id, display, smask, settings, budget, sink, &mut report)?;
        apply(doc, id, image, budget);
        if let Some(mid) = smask {
            apply(doc, mid, mask, budget);
        }
        stage.report(n as u64 + 1, total);
    }
    Ok(report)
}

/// Stores the stage's new encoding. Without one (nothing smaller, a colour space or layout this
/// stage does not handle, damaged data) the stream still gets the generic lossless recompression
/// it was held back from: a stronger deflate of its existing data can beat every re-encoding.
fn apply(doc: &mut Document, id: ObjectId, encoded: Option<Encoded>, budget: &mut Budget) {
    let new = match encoded {
        Some(e) => Some((e.dict, e.content)),
        None => streams::recompress_one(doc, id, false, budget),
    };
    if let Some((dict, content)) = new {
        doc.objects.insert(id, Object::Stream(Stream::new(dict, content)));
    }
}

#[allow(clippy::too_many_arguments)]
fn process(
    doc: &Document,
    id: ObjectId,
    display: Option<(f64, f64)>,
    smask: Option<ObjectId>,
    s: &Settings,
    budget: &mut Budget,
    sink: &dyn ProgressSink,
    report: &mut Report,
) -> Result<(Option<Encoded>, Option<Encoded>), CodecError> {
    let Some(Object::Stream(stream)) = doc.objects.get(&id) else { return Ok((None, None)) };
    let Some(chain) = filters::chain(doc, &stream.dict) else { return Ok((None, None)) };
    let dct = chain.last() == Some(Filter::Dct);
    let Some(info) = info(doc, &stream.dict, dct) else { return Ok((None, None)) };
    let resample_ok = s.lossy() && !info.colour_key && !info.matte && info.bpc >= 8 || is_indexed_resample(&info, s);
    let (tw, th) = match display {
        Some(extent) if resample_ok && info.bpc != 1 => target(info.width, info.height, extent, s.dpi),
        _ => (info.width, info.height),
    };
    let image = if dct {
        process_dct(stream, &chain, &info, (tw, th), s, sink)?
    } else {
        process_raw(stream, &chain, &info, (tw, th), s, budget, sink)?
    };
    let replaced = image.as_ref();
    let resized = replaced.is_some_and(|e| {
        e.dict.get(b"Width").and_then(Object::as_i64).ok() != Some(i64::from(info.width))
            || e.dict.get(b"Height").and_then(Object::as_i64).ok() != Some(i64::from(info.height))
    });
    if let Some(e) = replaced {
        if resized {
            report.resampled += 1;
        }
        let was_dct = dct;
        let is_dct = matches!(e.dict.get(b"Filter").and_then(Object::as_name), Ok(b"DCTDecode"));
        if is_dct && !was_dct {
            report.to_jpeg += 1;
        } else if !resized {
            report.recompressed += 1;
        }
    }
    let scale = resized.then(|| (f64::from(tw) / f64::from(info.width), f64::from(th) / f64::from(info.height)));
    Ok((image, smask.and_then(|m| process_smask(doc, m, scale, budget))))
}

fn is_indexed_resample(info: &Info, s: &Settings) -> bool {
    s.lossy() && !info.colour_key && !info.matte && matches!(&info.cs, Cs::Indexed { base, .. } if base.dct_ok())
}

fn base_dict(stream: &Stream, width: u32, height: u32) -> Dictionary {
    let mut d = stream.dict.clone();
    for k in [b"Filter".as_slice(), b"DecodeParms", b"F", b"DP", b"Length", b"FFilter", b"FDecodeParms", b"DL"] {
        d.remove(k);
    }
    d.set("Width", i64::from(width));
    d.set("Height", i64::from(height));
    d
}

fn jpeg_dict(stream: &Stream, width: u32, height: u32) -> Dictionary {
    let mut d = base_dict(stream, width, height);
    d.set("Filter", Object::Name(b"DCTDecode".to_vec()));
    d.set("BitsPerComponent", 8);
    d
}

/// Does a JPEG stand in for the original in a PDF: same size and components, the colour
/// transform a reader assumes, and a coding every reader decodes.
fn jpeg_matches(data: &[u8], width: u32, height: u32, components: u8) -> bool {
    jpeg_info(data).is_some_and(|i| {
        let (n, transformed) = i.colour_model();
        i.width == width
            && i.height == height
            && n == components
            && i.is_pdf_safe()
            && match n {
                3 => transformed,
                4 => !transformed,
                _ => true,
            }
    })
}

fn process_dct(
    stream: &Stream,
    chain: &Chain,
    info: &Info,
    (tw, th): (u32, u32),
    s: &Settings,
    sink: &dyn ProgressSink,
) -> Result<Option<Encoded>, CodecError> {
    let k = chain.generic_prefix();
    let jpeg: Cow<'_, [u8]> = if k == 0 {
        Cow::Borrowed(&stream.content)
    } else {
        match filters::decode(&stream.content, chain, k, false, MAX_IMAGE_BYTES as usize) {
            Ok((d, _)) => Cow::Owned(d),
            Err(_) => return Ok(None),
        }
    };
    let Some(ji) = jpeg_info(&jpeg) else { return Ok(None) };
    if ji.width != info.width || ji.height != info.height || usize::from(ji.components) != info.cs.components() {
        return Ok(None);
    }
    let original = stream.content.len();
    // An explicit /ColorTransform or a non-default colour model means readers interpret the
    // coded data unusually; only the unchanged JPEG may then stand in for it.
    let explicit = chain.parms.get(k).cloned().flatten().filter(|p| p.has(b"ColorTransform"));
    let standard = explicit.is_none() && jpeg_matches(&jpeg, info.width, info.height, ji.components);
    if standard
        && (tw, th) != (info.width, info.height)
        && let Some(raster) = decode_jpeg(&jpeg)
        && raster.width == info.width
        && raster.height == info.height
    {
        let small = downsample(&raster, tw, th);
        check_cancel(sink)?;
        if let Some(data) = encode_dct(&small, s, ji.adobe_transform.is_some(), sink)?
            && data.len() < original
        {
            return Ok(Some(Encoded { dict: jpeg_dict(stream, tw, th), content: data }));
        }
    }
    // Same pixels: let the images codec optimise the JPEG itself. CMYK JPEGs carry Adobe's
    // inverted convention that the PDF's /Decode depends on, so they are never handed over. PDF
    // readers ignore EXIF orientation, so the codec must not see one and turn the pixels.
    let mut best = (k > 0).then(|| jpeg.to_vec());
    let mut optimised = false;
    if standard && ji.components != 4 {
        let config = s.embedded.config();
        if let Some(r) = embedded::compress(&imageutil::upright(&jpeg), "image.jpg", &config, Changes::default(), sink)?
            && jpeg_matches(&r.data, info.width, info.height, ji.components)
            && best.as_ref().is_none_or(|b| r.data.len() < b.len())
        {
            best = Some(r.data);
            optimised = true;
        }
    }
    Ok(best.filter(|b| b.len() < original).map(|content| {
        let mut dict = jpeg_dict(stream, info.width, info.height);
        if let Some(parms) = explicit.filter(|_| !optimised) {
            dict.set("DecodeParms", parms);
        }
        Encoded { dict, content }
    }))
}

/// Lossy DCT encoding through the images codec (gray/RGB, via a lossless PNG intermediate), or
/// the built-in encoder for CMYK and whenever the codec returns nothing usable. A CMYK result
/// carries an Adobe marker only when `adobe_marker` says the image had one: some readers invert
/// CMYK samples when they see it, so its presence must not change.
fn encode_dct(
    r: &Raster,
    s: &Settings,
    adobe_marker: bool,
    sink: &dyn ProgressSink,
) -> Result<Option<Vec<u8>>, CodecError> {
    if r.channels != 4
        && let Some(png) = imageutil::encode_png_intermediate(r)
    {
        let to_jpeg = Changes { target_format: Some("jpeg"), ..Changes::default() };
        if let Some(result) = embedded::compress(&png, "image.png", &s.embedded.config(), to_jpeg, sink)?
            && jpeg_matches(&result.data, r.width, r.height, r.channels)
        {
            return Ok(Some(result.data));
        }
    }
    let encoded = imageutil::encode_jpeg(r, s.jpeg_quality())
        .map(|d| if r.channels == 4 && !adobe_marker { imageutil::without_adobe_marker(&d) } else { d });
    Ok(encoded.filter(|d| jpeg_matches(d, r.width, r.height, r.channels)))
}

fn flate_parms(width: u32, components: usize, bpc: usize) -> Dictionary {
    let mut p = Dictionary::new();
    p.set("Predictor", 15);
    p.set("Colors", components as i64);
    p.set("BitsPerComponent", bpc as i64);
    p.set("Columns", i64::from(width));
    p
}

/// Flate of raw samples. At 8 bits per sample and above, PNG-predicted and plain samples compete:
/// prediction wins on photographs, while graphics with long repeated runs often deflate better as
/// they are. A fast deflate ranks the two and only close calls are encoded both ways at full
/// strength: on a screenshot-heavy 4 MB manual this matched the size of always encoding both at
/// full strength in about a third less time.
fn encode_flate(
    data: &[u8],
    width: u32,
    components: usize,
    bpc: usize,
    budget: &mut Budget,
) -> (Vec<u8>, Option<Dictionary>) {
    if bpc < 8 {
        return (deflate::compress(data, Framing::Zlib, budget), None);
    }
    let row = width as usize * components * bpc / 8;
    let predicted = imageutil::png_predict(data, row, components * bpc / 8);
    let parms = || Some(flate_parms(width, components, bpc));
    let quick = |d: &[u8]| deflate::zlib_rs(d, Framing::Zlib, 2).len();
    let (with, without) = (quick(&predicted), quick(data));
    if without < with && (with - without) * 100 > without * PLAIN_WINS_PERCENT {
        return (deflate::compress(data, Framing::Zlib, budget), None);
    }
    if with < without && (without - with) * 100 > with * PREDICTED_WINS_PERCENT {
        return (deflate::compress(&predicted, Framing::Zlib, budget), parms());
    }
    let with = deflate::zlib_rs(&predicted, Framing::Zlib, 9);
    let without = deflate::zlib_rs(data, Framing::Zlib, 9);
    if without.len() <= with.len() {
        (deflate::refine(data, Framing::Zlib, without, budget), None)
    } else {
        (deflate::refine(&predicted, Framing::Zlib, with, budget), parms())
    }
}

fn flate_dict(stream: &Stream, width: u32, height: u32, bpc: usize, parms: Option<Dictionary>) -> Dictionary {
    let mut d = base_dict(stream, width, height);
    d.set("Filter", Object::Name(b"FlateDecode".to_vec()));
    d.set("BitsPerComponent", bpc as i64);
    if let Some(p) = parms {
        d.set("DecodeParms", p);
    }
    d
}

fn row_bytes(width: u32, components: usize, bpc: usize) -> usize {
    (width as usize * components * bpc).div_ceil(8)
}

/// Raw samples of all filters decoded, exactly `height` rows long.
fn decode_raw(
    stream: &Stream,
    chain: &Chain,
    width: u32,
    height: u32,
    components: usize,
    bpc: usize,
) -> Option<Vec<u8>> {
    let expected = row_bytes(width, components, bpc).checked_mul(height as usize)?;
    let mut data = if chain.is_empty() {
        stream.content.clone()
    } else {
        filters::decode_all(&stream.content, chain, expected.saturating_add(expected / 4 + 4096)).ok()?
    };
    // Short data renders as a partly blank image in viewers; leave such images untouched.
    if data.len() < expected {
        return None;
    }
    data.truncate(expected);
    Some(data)
}

/// 8-bit samples (16-bit images keep their high bytes).
fn to_raster(data: &[u8], width: u32, height: u32, components: usize, bpc: usize) -> Option<Raster> {
    let samples = match bpc {
        8 => data.to_vec(),
        16 => data.chunks_exact(2).map(|p| p[0]).collect(),
        _ => return None,
    };
    Some(Raster { width, height, channels: u8::try_from(components).ok()?, data: samples })
}

/// Sample values of a packed row-aligned buffer (1, 2, 4 or 8 bits).
fn unpack(data: &[u8], width: u32, height: u32, bpc: usize) -> Vec<u8> {
    if bpc == 8 {
        return data.to_vec();
    }
    let row = row_bytes(width, 1, bpc);
    let per_byte = 8 / bpc;
    let mask = ((1u16 << bpc) - 1) as u8;
    let mut out = Vec::with_capacity(width as usize * height as usize);
    for r in data.chunks_exact(row).take(height as usize) {
        for x in 0..width as usize {
            let byte = r[x / per_byte];
            let shift = 8 - bpc * (x % per_byte + 1);
            out.push((byte >> shift) & mask);
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn process_raw(
    stream: &Stream,
    chain: &Chain,
    info: &Info,
    (tw, th): (u32, u32),
    s: &Settings,
    budget: &mut Budget,
    sink: &dyn ProgressSink,
) -> Result<Option<Encoded>, CodecError> {
    let comps = info.cs.components();
    let Some(data) = decode_raw(stream, chain, info.width, info.height, comps, info.bpc) else {
        return Ok(None);
    };
    let original = stream.content.len();
    let resize = (tw, th) != (info.width, info.height);
    check_cancel(sink)?;

    if let Cs::Indexed { base, base_obj, hival, palette } = &info.cs
        && is_indexed_resample(info, s)
        && info.default_decode
    {
        let indices = unpack(&data, info.width, info.height, info.bpc);
        let n = base.components();
        if palette.len() >= (hival + 1) * n {
            let expanded = Raster {
                width: info.width,
                height: info.height,
                channels: n as u8,
                data: indices
                    .iter()
                    .flat_map(|&i| {
                        let i = usize::from(i).min(*hival) * n;
                        palette[i..i + n].iter().copied()
                    })
                    .collect(),
            };
            let small = if resize { downsample(&expanded, tw, th) } else { expanded };
            if is_photographic(&small)
                && let Some(jpeg) = encode_dct(&small, s, false, sink)?
                && jpeg.len() < original
            {
                let mut dict = jpeg_dict(stream, tw, th);
                dict.set("ColorSpace", base_obj.clone());
                dict.remove(b"Decode");
                return Ok(Some(Encoded { dict, content: jpeg }));
            }
            if resize {
                let quantised = requantise(&small, &palette[..(hival + 1) * n]);
                let (content, parms) = encode_flate(&quantised, tw, 1, 8, budget);
                if content.len() < original {
                    return Ok(Some(Encoded { dict: flate_dict(stream, tw, th, 8, parms), content }));
                }
            }
        }
    }

    let lossy_path = s.lossy() && matches!(info.bpc, 8 | 16) && !matches!(info.cs, Cs::Indexed { .. });
    if lossy_path && let Some(raster) = to_raster(&data, info.width, info.height, comps, info.bpc) {
        let small = if resize { downsample(&raster, tw, th) } else { raster };
        let mut best: Option<Encoded> = None;
        if info.cs.dct_ok()
            && !info.colour_key
            && matches!(comps, 1 | 3 | 4)
            && is_photographic(&small)
            && let Some(jpeg) = encode_dct(&small, s, false, sink)?
        {
            best = Some(Encoded { dict: jpeg_dict(stream, tw, th), content: jpeg });
        }
        // Narrowing 16-bit samples would break a colour-key `/Mask`, whose ranges are in 16-bit units.
        if best.is_none() && (resize || (info.bpc == 16 && !info.colour_key)) {
            let (content, parms) = encode_flate(&small.data, tw, comps, 8, budget);
            best = Some(Encoded { dict: flate_dict(stream, tw, th, 8, parms), content });
        }
        if let Some(b) = best.filter(|b| b.content.len() < original) {
            return Ok(Some(b));
        }
    }

    // Lossless: same samples, better prediction and deflate.
    let (content, parms) = encode_flate(&data, info.width, comps, info.bpc, budget);
    Ok((content.len() < original)
        .then(|| Encoded { dict: flate_dict(stream, info.width, info.height, info.bpc, parms), content }))
}

/// Nearest palette entry for every pixel (squared distance), cached per colour.
fn requantise(r: &Raster, palette: &[u8]) -> Vec<u8> {
    let n = usize::from(r.channels);
    let entries: Vec<&[u8]> = palette.chunks_exact(n).collect();
    let mut cache: HashMap<u32, u8> = HashMap::new();
    r.data
        .chunks_exact(n)
        .map(|px| {
            let key = px.iter().fold(0u32, |a, &v| a << 8 | u32::from(v));
            *cache.entry(key).or_insert_with(|| {
                entries
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, e)| e.iter().zip(px).map(|(a, b)| u32::from(a.abs_diff(*b)).pow(2)).sum::<u32>())
                    .map_or(0, |(i, _)| i as u8)
            })
        })
        .collect()
}

/// A soft mask follows its image: resampled by the same factors, always lossless.
fn process_smask(doc: &Document, id: ObjectId, scale: Option<(f64, f64)>, budget: &mut Budget) -> Option<Encoded> {
    let Some(Object::Stream(stream)) = doc.objects.get(&id) else { return None };
    let int = |k: &[u8]| stream.dict.get(k).ok().and_then(|v| number(doc, v)).filter(|v| v.fract() == 0.0 && *v >= 1.0);
    let (Some(chain), Some(width), Some(height)) = (filters::chain(doc, &stream.dict), int(b"Width"), int(b"Height"))
    else {
        return None;
    };
    let (width, height) = (width as u32, height as u32);
    let bpc = int(b"BitsPerComponent").unwrap_or(8.0) as usize;
    if !matches!(bpc, 1 | 2 | 4 | 8 | 16) || !imageutil::within_limits(u64::from(width), u64::from(height), 2.0) {
        return None;
    }
    let data = decode_raw(stream, &chain, width, height, 1, bpc)?;
    let original = stream.content.len();
    if let Some((sx, sy)) = scale
        && bpc == 8
        && !stream.dict.has(b"Matte")
    {
        let tw = (f64::from(width) * sx).round().clamp(1.0, f64::from(width)) as u32;
        let th = (f64::from(height) * sy).round().clamp(1.0, f64::from(height)) as u32;
        let small = downsample(&Raster { width, height, channels: 1, data }, tw, th);
        let (content, parms) = encode_flate(&small.data, tw, 1, 8, budget);
        return Some(Encoded { dict: flate_dict(stream, tw, th, 8, parms), content });
    }
    let (content, parms) = encode_flate(&data, width, 1, bpc, budget);
    (content.len() < original).then(|| Encoded { dict: flate_dict(stream, width, height, bpc, parms), content })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::imageutil::tests::{graphic, photo};
    use lighter_plugin_sdk::NullSink;
    use lighter_plugin_sdk::common::MetadataMode;
    use lopdf::dictionary;

    fn settings(intensity: Intensity) -> Settings {
        Settings {
            intensity,
            dpi: 150.0,
            embedded: EmbeddedSettings { intensity, metadata: MetadataMode::Strip, quality: None, threads: 1 },
        }
    }

    fn image_stream(r: &Raster, dct: bool) -> Stream {
        let cs = match r.channels {
            1 => "DeviceGray",
            3 => "DeviceRGB",
            _ => "DeviceCMYK",
        };
        let dict = dictionary! { "Type" => "XObject", "Subtype" => "Image", "Width" => i64::from(r.width), "Height" => i64::from(r.height), "ColorSpace" => cs, "BitsPerComponent" => 8 };
        if dct {
            let mut d = dict;
            d.set("Filter", "DCTDecode");
            Stream::new(d, imageutil::encode_jpeg(r, 95).unwrap())
        } else {
            let mut d = dict;
            d.set("Filter", "FlateDecode");
            Stream::new(d, deflate::zlib_rs(&r.data, Framing::Zlib, 6))
        }
    }

    fn run_one(stream: Stream, extent: Option<(f64, f64)>, s: &Settings) -> (Stream, Report) {
        let mut doc = Document::with_version("1.7");
        let id = doc.add_object(stream);
        let mut analysis = Analysis::default();
        if let Some(e) = extent {
            analysis.image_extent.insert(id, e);
            analysis.owners.insert((1000, 0));
            analysis.referrers.insert(id, vec![(1000, 0)]);
        }
        let candidates = candidates(&doc, &analysis);
        assert_eq!(candidates.images, [id]);
        let report =
            run(&mut doc, &candidates, &analysis, s, &mut Budget::new(), &Stage::new(&NullSink, 0, 100), &NullSink)
                .unwrap();
        (doc.objects[&id].as_stream().unwrap().clone(), report)
    }

    fn dims(s: &Stream) -> (i64, i64) {
        (s.dict.get(b"Width").unwrap().as_i64().unwrap(), s.dict.get(b"Height").unwrap().as_i64().unwrap())
    }

    #[test]
    fn target_dimensions() {
        // 3000 px across 2 in = 1500 dpi → 150 dpi = 300 px.
        assert_eq!(target(3000, 1500, (144.0, 72.0), 150.0), (300, 150));
        assert_eq!(target(300, 150, (144.0, 72.0), 150.0), (300, 150));
        assert_eq!(target(200, 200, (72.0, 72.0), 150.0), (200, 200), "200 dpi is within 1.5x");
    }

    #[test]
    fn high_dpi_dct_is_resampled() {
        let src = photo(1200, 900, 3);
        let original = image_stream(&src, true);
        let before = original.content.len();
        let (out, report) = run_one(original, Some((72.0, 54.0)), &settings(Intensity::Balanced));
        assert_eq!(dims(&out), (150, 113));
        assert!(out.content.len() < before / 10);
        assert_eq!(report.resampled, 1);
        let info = jpeg_info(&out.content).unwrap();
        assert_eq!((info.width, info.height, info.components), (150, 113, 3));
    }

    #[test]
    fn flate_photo_becomes_jpeg_and_graphics_stay_lossless() {
        let (out, report) =
            run_one(image_stream(&photo(400, 300, 3), false), Some((400.0, 300.0)), &settings(Intensity::Balanced));
        assert_eq!(out.dict.get(b"Filter").unwrap().as_name().unwrap(), b"DCTDecode");
        assert_eq!(report.to_jpeg, 1);

        let g = graphic(400, 300);
        let (out, _) = run_one(image_stream(&g, false), Some((400.0, 300.0)), &settings(Intensity::Balanced));
        assert_eq!(out.dict.get(b"Filter").unwrap().as_name().unwrap(), b"FlateDecode");
        let chain = filters::chain(&Document::new(), &out.dict).unwrap();
        assert_eq!(filters::decode_all(&out.content, &chain, 1 << 24).unwrap(), g.data);
    }

    #[test]
    fn lossless_never_resamples_or_converts() {
        let src = photo(800, 600, 3);
        let (out, report) = run_one(image_stream(&src, false), Some((72.0, 54.0)), &settings(Intensity::Lossless));
        assert_eq!(dims(&out), (800, 600));
        assert_eq!(report.resampled, 0);
        let chain = filters::chain(&Document::new(), &out.dict).unwrap();
        assert_eq!(filters::decode_all(&out.content, &chain, 1 << 24).unwrap(), src.data);
    }

    #[test]
    fn unknown_placement_is_not_resampled() {
        let (out, report) = run_one(image_stream(&photo(1200, 900, 1), true), None, &settings(Intensity::Aggressive));
        assert_eq!(dims(&out), (1200, 900));
        assert_eq!(report.resampled, 0);
    }

    #[test]
    fn cmyk_jpeg_keeps_its_samples() {
        let src = photo(600, 400, 4);
        let (out, _) = run_one(image_stream(&src, true), Some((72.0, 48.0)), &settings(Intensity::Balanced));
        assert_eq!(dims(&out), (150, 100));
        let back = decode_jpeg(&out.content).unwrap();
        let reference = downsample(&src, 150, 100);
        let mean: f64 = back.data.iter().zip(&reference.data).map(|(a, b)| f64::from(a.abs_diff(*b))).sum::<f64>()
            / back.data.len() as f64;
        assert!(mean < 6.0, "CMYK samples drifted by {mean}");
    }

    #[test]
    fn smask_follows_its_image() {
        let mut doc = Document::with_version("1.7");
        let alpha = graphic(800, 600);
        let gray: Vec<u8> = alpha.data.chunks_exact(3).map(|p| p[0]).collect();
        let mask = doc.add_object(Stream::new(
            dictionary! { "Type" => "XObject", "Subtype" => "Image", "Width" => 800, "Height" => 600, "ColorSpace" => "DeviceGray", "BitsPerComponent" => 8 },
            gray,
        ));
        let mut stream = image_stream(&photo(800, 600, 3), true);
        stream.dict.set("SMask", mask);
        let id = doc.add_object(stream);
        let mut analysis = Analysis::default();
        analysis.image_extent.insert(id, (96.0, 72.0));
        analysis.owners.insert((1000, 0));
        analysis.referrers.insert(id, vec![(1000, 0)]);
        analysis.referrers.insert(mask, vec![id]);
        let c = candidates(&doc, &analysis);
        assert_eq!(c.smasks.get(&mask), Some(&id));
        run(
            &mut doc,
            &c,
            &analysis,
            &settings(Intensity::Balanced),
            &mut Budget::new(),
            &Stage::new(&NullSink, 0, 100),
            &NullSink,
        )
        .unwrap();
        assert_eq!(dims(doc.objects[&id].as_stream().unwrap()), (200, 150));
        assert_eq!(dims(doc.objects[&mask].as_stream().unwrap()), (200, 150));
    }

    #[test]
    fn hostile_images_are_skipped() {
        let mut doc = Document::with_version("1.7");
        let huge = doc.add_object(Stream::new(
            dictionary! { "Subtype" => "Image", "Width" => 60000, "Height" => 60000, "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8, "Filter" => "FlateDecode" },
            deflate::zlib_rs(&[0u8; 1000], Framing::Zlib, 6),
        ));
        let short = doc.add_object(Stream::new(
            dictionary! { "Subtype" => "Image", "Width" => 100, "Height" => 100, "ColorSpace" => "DeviceGray", "BitsPerComponent" => 8 },
            vec![0u8; 50],
        ));
        let garbage = doc.add_object(Stream::new(
            dictionary! { "Subtype" => "Image", "Width" => 100, "Height" => 100, "ColorSpace" => "DeviceGray", "Filter" => "DCTDecode" },
            b"not a jpeg".to_vec(),
        ));
        let analysis = Analysis::default();
        let c = candidates(&doc, &analysis);
        let before = doc.objects.clone();
        run(
            &mut doc,
            &c,
            &analysis,
            &settings(Intensity::Aggressive),
            &mut Budget::new(),
            &Stage::new(&NullSink, 0, 100),
            &NullSink,
        )
        .unwrap();
        // Never resampled or re-encoded; at most the same samples losslessly recompressed.
        for id in [huge, short, garbage] {
            let (old, new) = (before[&id].as_stream().unwrap(), doc.objects[&id].as_stream().unwrap());
            assert_eq!(dims(old), dims(new));
            let decoded = |s: &Stream| {
                filters::chain(&doc, &s.dict).and_then(|c| filters::decode_all(&s.content, &c, 1 << 20).ok())
            };
            assert_eq!(decoded(old), decoded(new));
        }
        assert_eq!(doc.objects[&garbage], before[&garbage]);
    }

    #[test]
    fn graphics_keep_the_smaller_of_plain_and_predicted_flate() {
        // Identical rows of a short repeating pattern: plain deflate finds the long matches.
        let row: Vec<u8> = (0..600u32).map(|i| [0u8, 255, 17, 80, 255, 3][(i % 6) as usize]).collect();
        let data = row.repeat(200);
        let (content, parms) = encode_flate(&data, 200, 3, 8, &mut Budget::none());
        let predicted = deflate::zlib_rs(&imageutil::png_predict(&data, 600, 3), Framing::Zlib, 9);
        let plain = deflate::zlib_rs(&data, Framing::Zlib, 9);
        assert_eq!(content.len(), if parms.is_some() { predicted.len() } else { plain.len() });
        assert!(content.len() <= predicted.len().max(plain.len()));
        let dict = flate_dict(&Stream::new(dictionary! {}, vec![]), 200, 200, 8, parms);
        let chain = filters::chain(&Document::new(), &dict).unwrap();
        assert_eq!(filters::decode_all(&content, &chain, 1 << 24).unwrap(), data);
        // Text-like bars: plain deflate wins clearly.
        let bars = graphic(400, 300).data;
        let (_, parms) = encode_flate(&bars, 400, 3, 8, &mut Budget::none());
        let quick = |d: &[u8]| deflate::zlib_rs(d, Framing::Zlib, 9).len();
        assert_eq!(parms.is_some(), quick(&imageutil::png_predict(&bars, 1200, 3)) < quick(&bars));
        // A photograph predicts better.
        let p = photo(300, 200, 3);
        let (_, parms) = encode_flate(&p.data, 300, 3, 8, &mut Budget::none());
        assert!(parms.is_some());
    }

    #[test]
    fn colour_keyed_16_bit_images_keep_their_depth() {
        // The /Mask ranges are 16-bit sample values; narrowing the samples would break them.
        let samples: Vec<u8> = (0..64u32 * 48 * 3).flat_map(|i| ((i * 97 % 65_536) as u16).to_be_bytes()).collect();
        let key: Vec<Object> = [0, 1000, 0, 1000, 0, 1000].into_iter().map(Object::Integer).collect();
        let stream = Stream::new(
            dictionary! { "Subtype" => "Image", "Width" => 64, "Height" => 48, "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 16, "Mask" => key },
            samples.clone(),
        );
        let (out, _) = run_one(stream, Some((64.0, 48.0)), &settings(Intensity::Aggressive));
        assert_eq!(out.dict.get(b"BitsPerComponent").unwrap().as_i64().unwrap(), 16);
        let chain = filters::chain(&Document::new(), &out.dict).unwrap();
        assert_eq!(filters::decode_all(&out.content, &chain, 1 << 24).unwrap(), samples);
    }

    #[test]
    fn unimprovable_images_still_get_stream_recompression() {
        // The obsolete CalCMYK space is outside this stage's colour handling; the stored samples
        // still deflate.
        let space = Object::Array(vec![
            Object::Name(b"CalCMYK".to_vec()),
            Object::Dictionary(dictionary! { "WhitePoint" => vec![1.into(), 1.into(), 1.into()] }),
        ]);
        let samples: Vec<u8> =
            (0..200 * 100 * 4).map(|i: u32| if (i / 4 / 9).is_multiple_of(2) { 0 } else { 200 }).collect();
        let stream = Stream::new(
            dictionary! { "Subtype" => "Image", "Width" => 200, "Height" => 100, "ColorSpace" => space, "BitsPerComponent" => 8 },
            samples.clone(),
        );
        let (out, _) = run_one(stream, Some((200.0, 100.0)), &settings(Intensity::Balanced));
        assert!(out.content.len() < samples.len() / 10);
        let chain = filters::chain(&Document::new(), &out.dict).unwrap();
        assert_eq!(filters::decode_all(&out.content, &chain, 1 << 24).unwrap(), samples);
    }

    #[test]
    fn indexed_photo_expands_and_unpack_works() {
        assert_eq!(unpack(&[0b1011_0000], 4, 1, 2), [2, 3, 0, 0]);
        assert_eq!(unpack(&[0xA5], 2, 1, 4), [10, 5]);
        let r = Raster { width: 2, height: 1, channels: 3, data: vec![250, 0, 0, 0, 0, 240] };
        assert_eq!(requantise(&r, &[0, 0, 255, 255, 0, 0]), [1, 0]);
    }
}
