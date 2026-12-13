//! Display sizes of embedded pictures, so images shown far above the target resolution can be
//! resampled (Word's "Compress Pictures", automated). A picture is only resampled when every one
//! of its uses was understood; anything unfamiliar (VML, tiled fills, backgrounds, placeholders
//! without geometry, unparsable parts) leaves it at full resolution.

use std::collections::{HashMap, HashSet};

use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

use super::odf::length_pt;
use super::opc::{PartReader, parse_rels, resolve_target, source_of_rels};

const EMU_PER_INCH: f64 = 914_400.0;

/// Lowercase part name → largest display size in inches, or `None` when some use is unknown.
pub(crate) type Sizes = HashMap<String, Option<(f64, f64)>>;

fn record(sizes: &mut Sizes, part: &str, size: Option<(f64, f64)>) {
    let entry = sizes.entry(part.to_owned()).or_insert(size);
    *entry = match (*entry, size) {
        (Some(a), Some(b)) => Some((a.0.max(b.0), a.1.max(b.1))),
        _ => None,
    };
}

/// OOXML: walks every part that has picture relationships.
pub(crate) fn ooxml(names: &[String], read: &PartReader<'_>, is_media: &dyn Fn(&str) -> bool) -> Sizes {
    let mut sizes = Sizes::new();
    let present: HashSet<String> = names.iter().map(|n| n.to_ascii_lowercase()).collect();
    for rels_name in names.iter().filter(|n| n.to_ascii_lowercase().ends_with(".rels")) {
        let Some(source) = source_of_rels(rels_name) else { continue };
        let Some(rels) = read(rels_name).and_then(|x| parse_rels(&x).ok()) else { continue };
        let pictures: HashMap<String, String> = rels
            .iter()
            .filter(|r| !r.external)
            .map(|r| (r.id.clone(), resolve_target(&source, &r.target).to_ascii_lowercase()))
            .filter(|(_, t)| present.contains(t) && is_media(t))
            .collect();
        if pictures.is_empty() {
            continue;
        }
        let analysed = source.to_ascii_lowercase().ends_with(".xml")
            && read(&source).is_some_and(|xml| analyse_ooxml_part(&xml, &pictures, &mut sizes).is_ok());
        if !analysed {
            for target in pictures.values() {
                record(&mut sizes, target, None);
            }
        }
    }
    sizes
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Shape,
    Group,
    Drawing,
    BlipFill,
    Xfrm,
    Other,
}

#[derive(Debug)]
struct Blip {
    target: String,
    /// Visible fraction of the picture after cropping.
    visible: (f64, f64),
    tile: bool,
}

#[derive(Debug)]
struct Frame {
    kind: Kind,
    ext: Option<(f64, f64)>,
    chext: Option<(f64, f64)>,
    /// Cumulative group scale applying to this frame's own geometry.
    scale: Option<(f64, f64)>,
    blips: Vec<Blip>,
    fill: Option<Blip>,
}

impl Frame {
    fn child_scale(&self) -> Option<(f64, f64)> {
        let (sx, sy) = self.scale?;
        if self.kind != Kind::Group {
            return Some((sx, sy));
        }
        match (self.ext, self.chext) {
            (Some((w, h)), Some((cw, ch))) if cw > 0.0 && ch > 0.0 => Some((sx * w / cw, sy * h / ch)),
            _ => None,
        }
    }
}

fn kind_of(local: &[u8]) -> Kind {
    match local {
        b"pic" | b"sp" | b"cxnSp" | b"graphicFrame" | b"wsp" | b"contentPart" => Kind::Shape,
        b"grpSp" | b"wgp" => Kind::Group,
        b"inline" | b"anchor" => Kind::Drawing,
        b"blipFill" => Kind::BlipFill,
        b"xfrm" => Kind::Xfrm,
        _ => Kind::Other,
    }
}

fn attr_f64(e: &BytesStart<'_>, local: &[u8]) -> Option<f64> {
    e.attributes()
        .with_checks(false)
        .flatten()
        .find(|a| a.key.local_name().as_ref() == local)
        .and_then(|a| std::str::from_utf8(&a.value).ok()?.trim().parse::<f64>().ok().filter(|v| v.is_finite()))
}

fn nearest(stack: &[Frame], kinds: &[Kind]) -> Option<usize> {
    stack.iter().rposition(|f| kinds.contains(&f.kind))
}

fn analyse_ooxml_part(xml: &[u8], pictures: &HashMap<String, String>, sizes: &mut Sizes) -> Result<(), ()> {
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().trim_text(false);
    let mut stack: Vec<Frame> = Vec::new();
    loop {
        match reader.read_event().map_err(|_| ())? {
            Event::Start(e) => {
                open_element(&e, &mut stack, pictures, sizes);
            }
            Event::Empty(e) => {
                open_element(&e, &mut stack, pictures, sizes);
                close_element(&mut stack, sizes);
            }
            Event::End(_) => {
                if stack.is_empty() {
                    return Err(());
                }
                close_element(&mut stack, sizes);
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if stack.is_empty() { Ok(()) } else { Err(()) }
}

fn open_element(e: &BytesStart<'_>, stack: &mut Vec<Frame>, pictures: &HashMap<String, String>, sizes: &mut Sizes) {
    let name = e.local_name();
    let local = name.as_ref();
    let kind = kind_of(local);
    let parent_kind = stack.last().map(|f| f.kind);
    match local {
        b"ext" if parent_kind == Some(Kind::Xfrm) => {
            if let (Some(cx), Some(cy)) = (attr_f64(e, b"cx"), attr_f64(e, b"cy"))
                && let Some(i) = nearest(stack, &[Kind::Shape, Kind::Group])
            {
                stack[i].ext = Some((cx, cy));
            }
        }
        b"chExt" if parent_kind == Some(Kind::Xfrm) => {
            if let (Some(cx), Some(cy)) = (attr_f64(e, b"cx"), attr_f64(e, b"cy"))
                && let Some(i) = nearest(stack, &[Kind::Group, Kind::Shape])
                && stack[i].kind == Kind::Group
            {
                stack[i].chext = Some((cx, cy));
            }
        }
        b"extent" if parent_kind == Some(Kind::Drawing) => {
            if let (Some(cx), Some(cy)) = (attr_f64(e, b"cx"), attr_f64(e, b"cy"))
                && let Some(last) = stack.last_mut()
            {
                last.ext = Some((cx, cy));
            }
        }
        b"blip" => {
            let embed = e
                .attributes()
                .with_checks(false)
                .flatten()
                .find(|a| a.key.local_name().as_ref() == b"embed" && a.key.prefix().is_some())
                .and_then(|a| String::from_utf8(a.value.into_owned()).ok());
            if let Some(target) = embed.and_then(|id| pictures.get(&id).cloned()) {
                match stack.last_mut() {
                    Some(Frame { kind: Kind::BlipFill, fill: Some(blip), .. }) => blip.target = target,
                    _ => record(sizes, &target, None),
                }
            }
        }
        b"srcRect" if parent_kind == Some(Kind::BlipFill) => {
            let get = |k: &[u8]| attr_f64(e, k).unwrap_or(0.0) / 100_000.0;
            let (l, t, r, b) = (get(b"l"), get(b"t"), get(b"r"), get(b"b"));
            if let Some(Frame { fill: Some(blip), .. }) = stack.last_mut() {
                blip.visible = (1.0 - l - r, 1.0 - t - b);
            }
        }
        b"tile" if parent_kind == Some(Kind::BlipFill) => {
            if let Some(Frame { fill: Some(blip), .. }) = stack.last_mut() {
                blip.tile = true;
            }
        }
        _ => {
            // Any other reference to a picture (VML imagedata, OLE previews) is a use we cannot size.
            for a in e.attributes().with_checks(false).flatten() {
                if a.key.prefix().is_some()
                    && matches!(a.key.local_name().as_ref(), b"id" | b"embed" | b"link" | b"pict")
                    && let Ok(v) = std::str::from_utf8(&a.value)
                    && let Some(target) = pictures.get(v)
                {
                    record(sizes, target, None);
                }
            }
        }
    }
    let scale = match stack.last() {
        Some(parent) => parent.child_scale(),
        None => Some((1.0, 1.0)),
    };
    // A fill collects its blip, crop and tiling in whatever order they appear.
    let fill = (kind == Kind::BlipFill).then(|| Blip { target: String::new(), visible: (1.0, 1.0), tile: false });
    stack.push(Frame { kind, ext: None, chext: None, scale, blips: Vec::new(), fill });
}

fn close_element(stack: &mut Vec<Frame>, sizes: &mut Sizes) {
    let Some(frame) = stack.pop() else { return };
    match frame.kind {
        Kind::BlipFill => {
            if let Some(blip) = frame.fill.filter(|b| !b.target.is_empty()) {
                match nearest(stack, &[Kind::Shape]) {
                    Some(i) => stack[i].blips.push(blip),
                    None => record(sizes, &blip.target, None),
                }
            }
        }
        Kind::Shape => {
            let ext = frame.ext.or_else(|| nearest(stack, &[Kind::Drawing]).and_then(|i| stack[i].ext));
            for blip in frame.blips {
                let size = match (ext, frame.scale) {
                    (Some((cx, cy)), Some((sx, sy)))
                        if !blip.tile && cx > 0.0 && cy > 0.0 && blip.visible.0 > 0.01 && blip.visible.1 > 0.01 =>
                    {
                        Some((cx * sx / EMU_PER_INCH / blip.visible.0, cy * sy / EMU_PER_INCH / blip.visible.1))
                    }
                    _ => None,
                };
                record(sizes, &blip.target, size);
            }
        }
        _ => {}
    }
}

/// ODF: `draw:frame` sizes around `draw:image`; clipped, scaled or relatively sized frames and
/// every other kind of picture reference (fills, bullets, backgrounds) count as unknown. Every XML
/// part is read, embedded objects (`Object 1/content.xml`) included, with references resolved
/// against the part's own folder. One unreadable part leaves every picture at full resolution,
/// since it may show any of them.
pub(crate) fn odf(names: &[String], read: &PartReader<'_>, is_media: &dyn Fn(&str) -> bool) -> Sizes {
    let mut sizes = Sizes::new();
    let xml_parts = names.iter().filter(|n| {
        let lower = n.to_ascii_lowercase();
        lower.ends_with(".xml") && !lower.starts_with("meta-inf/")
    });
    for part in xml_parts {
        let Some(xml) = read(part) else { return Sizes::new() };
        let clipped = clipped_styles(&xml);
        if analyse_odf_part(part, &xml, &clipped, is_media, &mut sizes).is_err() {
            return Sizes::new();
        }
    }
    sizes
}

fn clipped_styles(xml: &[u8]) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut reader = Reader::from_reader(xml);
    let mut style_stack: Vec<Option<String>> = Vec::new();
    loop {
        let event = match reader.read_event() {
            Ok(e) => e,
            Err(_) => return out,
        };
        match event {
            Event::Start(ref e) | Event::Empty(ref e) => {
                let local = e.local_name();
                let own = if local.as_ref() == b"style" { attr_string(e, b"name") } else { None };
                let current = own.clone().or_else(|| style_stack.iter().rev().flatten().next().cloned());
                if local.as_ref() == b"graphic-properties"
                    && let Some(clip) = attr_string(e, b"clip")
                    && clip.trim() != "auto"
                    && let Some(name) = current
                {
                    out.insert(name);
                }
                if matches!(event, Event::Start(_)) {
                    style_stack.push(own);
                }
            }
            Event::End(_) => {
                style_stack.pop();
            }
            Event::Eof => return out,
            _ => {}
        }
    }
}

fn attr_string(e: &BytesStart<'_>, local: &[u8]) -> Option<String> {
    e.attributes()
        .with_checks(false)
        .flatten()
        .find(|a| a.key.local_name().as_ref() == local)
        .and_then(|a| a.unescape_value().ok().map(|v| v.into_owned()))
}

fn analyse_odf_part(
    part: &str,
    xml: &[u8],
    clipped: &HashSet<String>,
    is_media: &dyn Fn(&str) -> bool,
    sizes: &mut Sizes,
) -> Result<(), ()> {
    let mut reader = Reader::from_reader(xml);
    // Each open element: Some(frame size) for a sizeable draw:frame, None otherwise.
    let mut stack: Vec<Option<Option<(f64, f64)>>> = Vec::new();
    loop {
        let event = reader.read_event().map_err(|_| ())?;
        match event {
            Event::Start(ref e) | Event::Empty(ref e) => {
                let local = e.local_name();
                let mut frame = None;
                if local.as_ref() == b"frame" {
                    let size = match (attr_string(e, b"width"), attr_string(e, b"height")) {
                        (Some(w), Some(h)) => length_pt(&w).zip(length_pt(&h)).map(|(w, h)| (w / 72.0, h / 72.0)),
                        _ => None,
                    };
                    let transformed = attr_string(e, b"transform")
                        .is_some_and(|t| t.contains("scale") || t.contains("matrix") || t.contains("skew"));
                    let clip = attr_string(e, b"style-name").is_some_and(|s| clipped.contains(&s));
                    // A size relative to the page or paragraph follows the layout, not svg:width.
                    let relative = [b"rel-width".as_slice(), b"rel-height"]
                        .iter()
                        .any(|k| attr_string(e, k).is_some_and(|v| v.trim().ends_with('%')));
                    frame = Some(size.filter(|_| !transformed && !clip && !relative));
                }
                if let Some(href) = attr_string(e, b"href")
                    && !href.contains("://")
                    && !href.starts_with('#')
                {
                    let target = resolve_target(part, &href).to_ascii_lowercase();
                    if is_media(&target) {
                        let in_frame = local.as_ref() == b"image";
                        let size = if in_frame { stack.iter().rev().flatten().next().copied().flatten() } else { None };
                        record(sizes, &target, size);
                    }
                }
                if matches!(event, Event::Start(_)) {
                    stack.push(frame);
                }
            }
            Event::End(_) => {
                stack.pop().ok_or(())?;
            }
            Event::Eof => return Ok(()),
            _ => {}
        }
    }
}

/// Uniform downscale that brings the picture to `dpi` at its largest display size, when it is
/// shown above 1.5x that resolution; `None` keeps it as is.
pub(crate) fn scale_for(pixels: (u32, u32), inches: (f64, f64), dpi: f64) -> Option<f64> {
    let (w, h) = (f64::from(pixels.0), f64::from(pixels.1));
    if inches.0 <= 0.0 || inches.1 <= 0.0 || w < 2.0 || h < 2.0 {
        return None;
    }
    let effective = (w / inches.0).min(h / inches.1);
    if effective <= dpi * 1.5 {
        return None;
    }
    let scale = (dpi * inches.0 / w).max(dpi * inches.1 / h);
    (scale > 0.0 && scale < 0.95).then_some(scale)
}

/// Pixel size after a uniform `scale`, at least one pixel and never larger.
pub(crate) fn scaled((w, h): (u32, u32), scale: f64) -> (u32, u32) {
    let side = |v: u32| ((f64::from(v) * scale).round() as u32).clamp(1, v);
    (side(w), side(h))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pics() -> HashMap<String, String> {
        [
            ("rId5".to_owned(), "word/media/image1.jpeg".to_owned()),
            ("rId6".to_owned(), "word/media/image2.png".to_owned()),
        ]
        .into_iter()
        .collect()
    }

    #[test]
    fn docx_inline_picture_with_crop() {
        let xml = br#"<w:document><w:body><w:p><w:r><w:drawing><wp:inline><wp:extent cx="1828800" cy="914400"/><a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="rId5"><a:extLst><a:ext uri="{x}"/></a:extLst></a:blip><a:srcRect l="25000" r="25000"/><a:stretch/></pic:blipFill><pic:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="1828800" cy="914400"/></a:xfrm></pic:spPr></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p></w:body></w:document>"#;
        let mut sizes = Sizes::new();
        analyse_ooxml_part(xml, &pics(), &mut sizes).unwrap();
        let (w, h) = sizes["word/media/image1.jpeg"].unwrap();
        assert!((w - 4.0).abs() < 1e-9, "{w}");
        assert!((h - 1.0).abs() < 1e-9);
    }

    #[test]
    fn grouped_and_unknown_uses() {
        let xml = br#"<p:sld><p:cSld><p:bg><p:bgPr><a:blipFill><a:blip r:embed="rId6"/></a:blipFill></p:bgPr></p:bg><p:spTree><p:grpSp><p:grpSpPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="914400" cy="914400"/><a:chOff x="0" y="0"/><a:chExt cx="1828800" cy="1828800"/></a:xfrm></p:grpSpPr><p:pic><p:blipFill><a:blip r:embed="rId5"/></p:blipFill><p:spPr><a:xfrm><a:ext cx="1828800" cy="914400"/></a:xfrm></p:spPr></p:pic></p:grpSp></p:spTree></p:cSld></p:sld>"#;
        let mut sizes = Sizes::new();
        analyse_ooxml_part(xml, &pics(), &mut sizes).unwrap();
        let (w, h) = sizes["word/media/image1.jpeg"].unwrap();
        assert!((w - 1.0).abs() < 1e-9 && (h - 0.5).abs() < 1e-9, "{w} {h}");
        assert_eq!(sizes["word/media/image2.png"], None, "background fills are not sized");
    }

    #[test]
    fn vml_and_tiles_are_unknown() {
        let xml = br#"<w:document><v:shape><v:imagedata r:id="rId5"/></v:shape><wps:wsp><wps:spPr><a:xfrm><a:ext cx="100" cy="100"/></a:xfrm></wps:spPr><a:blipFill><a:blip r:embed="rId6"/><a:tile/></a:blipFill></wps:wsp></w:document>"#;
        let mut sizes = Sizes::new();
        analyse_ooxml_part(xml, &pics(), &mut sizes).unwrap();
        assert_eq!(sizes["word/media/image1.jpeg"], None);
        assert_eq!(sizes["word/media/image2.png"], None);
        assert!(analyse_ooxml_part(b"<a><b></a>", &pics(), &mut Sizes::new()).is_err());
    }

    #[test]
    fn odf_frames() {
        let xml = br#"<office:document-content><office:automatic-styles><style:style style:name="fr2"><style:graphic-properties fo:clip="rect(0cm, 1cm, 0cm, 0cm)"/></style:style></office:automatic-styles><office:body><draw:frame draw:style-name="fr1" svg:width="2in" svg:height="1in"><draw:image xlink:href="Pictures/a.jpg"/></draw:frame><draw:frame draw:style-name="fr2" svg:width="2in" svg:height="1in"><draw:image xlink:href="Pictures/b.png"/></draw:frame></office:body></office:document-content>"#;
        let clipped = clipped_styles(xml);
        assert!(clipped.contains("fr2"));
        let mut sizes = Sizes::new();
        analyse_odf_part("content.xml", xml, &clipped, &|_| true, &mut sizes).unwrap();
        assert_eq!(sizes["pictures/a.jpg"], Some((2.0, 1.0)));
        assert_eq!(sizes["pictures/b.png"], None);
    }

    #[test]
    fn odf_reads_every_part_and_resolves_per_folder() {
        let root = br#"<office:document-content><office:body><draw:frame svg:width="1in" svg:height="1in"><draw:image xlink:href="Pictures/a.png"/></draw:frame><draw:frame svg:width="1in" svg:height="1in"><draw:image xlink:href="./Pictures/c.png"/></draw:frame><draw:frame svg:width="6in" svg:height="4in" style:rel-width="100%"><draw:image xlink:href="Pictures/d.png"/></draw:frame></office:body></office:document-content>"#;
        // An embedded chart shows the root's picture a.png as a fill and its own picture b.png.
        let object = br#"<office:document-content><office:body><draw:fill-image xlink:href="../Pictures/a.png"/><draw:frame svg:width="3in" svg:height="2in"><draw:image xlink:href="Pictures/b.png"/></draw:frame></office:body></office:document-content>"#;
        let parts: Vec<(String, Vec<u8>)> = vec![
            ("content.xml".into(), root.to_vec()),
            ("Object 1/content.xml".into(), object.to_vec()),
            ("META-INF/manifest.xml".into(), b"<not-read".to_vec()),
        ];
        let names: Vec<String> = parts.iter().map(|(n, _)| n.clone()).collect();
        let read = |n: &str| parts.iter().find(|(p, _)| p == n).map(|(_, d)| d.clone());
        let sizes = odf(&names, &read, &|t| t.ends_with(".png"));
        assert_eq!(sizes["pictures/a.png"], None, "the fill in the object makes its size unknown");
        assert_eq!(sizes["object 1/pictures/b.png"], Some((3.0, 2.0)));
        assert_eq!(sizes["pictures/c.png"], Some((1.0, 1.0)));
        assert_eq!(sizes["pictures/d.png"], None, "relative width follows the layout");

        let broken: Vec<(String, Vec<u8>)> =
            vec![("content.xml".into(), root.to_vec()), ("styles.xml".into(), b"<a><b></a>".to_vec())];
        let names: Vec<String> = broken.iter().map(|(n, _)| n.clone()).collect();
        let read = |n: &str| broken.iter().find(|(p, _)| p == n).map(|(_, d)| d.clone());
        assert!(odf(&names, &read, &|_| true).is_empty(), "an unreadable part may show any picture");
    }

    #[test]
    fn scale_threshold() {
        assert_eq!(scale_for((3000, 2000), (2.0, 4.0 / 3.0), 150.0), Some(0.1));
        assert_eq!(scale_for((400, 300), (2.0, 1.5), 150.0), None);
        assert_eq!(scale_for((1000, 1000), (0.0, 1.0), 150.0), None);
        assert_eq!(scaled((3000, 2000), 0.1), (300, 200));
        assert_eq!(scaled((1200, 900), 0.125), (150, 113));
        assert_eq!(scaled((5, 3000), 0.01), (1, 30), "never below one pixel");
    }
}
