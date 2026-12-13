//! Reads every page, form and annotation appearance to learn how large each image is drawn and
//! which glyphs each font shows. Anything that cannot be followed (unparsable content, patterns,
//! Type 3 glyphs, form-field defaults) makes the objects it reaches ineligible for resampling or
//! subsetting rather than being guessed at.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use lopdf::{Dictionary, Document, Object, ObjectId};

use super::filters::{self, resolve};
use super::lexer::{Lexer, Operand};
use crate::limits::{MAX_CONTENT_DECODED, MAX_FORM_DEPTH, MAX_OPERATORS};

pub(crate) type Matrix = [f64; 6];

pub(crate) const IDENTITY: Matrix = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
const MAX_PAGES: usize = 1 << 20;
const MAX_PLACEMENTS: usize = 1 << 20;
const MAX_GSTATE_DEPTH: usize = 1 << 12;

/// `a` then `b`.
pub(crate) fn mul(a: &Matrix, b: &Matrix) -> Matrix {
    [
        a[0] * b[0] + a[1] * b[2],
        a[0] * b[1] + a[1] * b[3],
        a[2] * b[0] + a[3] * b[2],
        a[2] * b[1] + a[3] * b[3],
        a[4] * b[0] + a[5] * b[2] + b[4],
        a[4] * b[1] + a[5] * b[3] + b[5],
    ]
}

fn finite(m: &Matrix) -> bool {
    m.iter().all(|v| v.is_finite())
}

pub(crate) fn number(doc: &Document, o: &Object) -> Option<f64> {
    match resolve(doc, o) {
        Object::Integer(i) => Some(*i as f64),
        Object::Real(r) if r.is_finite() => Some(*r),
        _ => None,
    }
}

pub(crate) fn matrix_of(doc: &Document, dict: &Dictionary, key: &[u8]) -> Matrix {
    let Ok(Object::Array(a)) = dict.get(key).map(|o| resolve(doc, o)) else { return IDENTITY };
    if a.len() != 6 {
        return IDENTITY;
    }
    let mut m = IDENTITY;
    for (slot, o) in m.iter_mut().zip(a) {
        match number(doc, o) {
            Some(v) => *slot = v,
            None => return IDENTITY,
        }
    }
    m
}

pub(crate) fn rect_of(doc: &Document, o: &Object) -> Option<[f64; 4]> {
    let Object::Array(a) = resolve(doc, o) else { return None };
    if a.len() != 4 {
        return None;
    }
    let v: Vec<f64> = a.iter().map(|o| number(doc, o)).collect::<Option<_>>()?;
    Some([v[0].min(v[2]), v[1].min(v[3]), v[0].max(v[2]), v[1].max(v[3])])
}

/// A leaf of the page tree with its inherited attributes.
#[derive(Debug, Clone)]
pub(crate) struct Page {
    pub id: ObjectId,
    /// Object holding the effective `/Resources` key (the page or an ancestor).
    pub resources_owner: Option<ObjectId>,
    pub media_box: Option<[f64; 4]>,
    pub crop_box: Option<[f64; 4]>,
    pub rotate: i64,
    pub user_unit: f64,
}

/// Leaves of the page tree in order, tolerating cycles and missing `/Type` entries.
pub(crate) fn pages(doc: &Document) -> Vec<Page> {
    let mut out = Vec::new();
    let Some(root) = doc.trailer.get(b"Root").ok().map(|r| resolve(doc, r)).and_then(|r| r.as_dict().ok()) else {
        return out;
    };
    let Ok(Object::Reference(tree)) = root.get(b"Pages") else { return out };
    let mut visited = HashSet::new();
    struct Inherited {
        resources_owner: Option<ObjectId>,
        media_box: Option<[f64; 4]>,
        crop_box: Option<[f64; 4]>,
        rotate: i64,
    }
    let mut stack =
        vec![(*tree, Rc::new(Inherited { resources_owner: None, media_box: None, crop_box: None, rotate: 0 }))];
    while let Some((id, inherited)) = stack.pop() {
        if !visited.insert(id) || out.len() >= MAX_PAGES {
            continue;
        }
        let Some(dict) = doc.objects.get(&id).and_then(|o| o.as_dict().ok()) else { continue };
        let here = Inherited {
            resources_owner: if dict.has(b"Resources") { Some(id) } else { inherited.resources_owner },
            media_box: dict.get(b"MediaBox").ok().and_then(|b| rect_of(doc, b)).or(inherited.media_box),
            crop_box: dict.get(b"CropBox").ok().and_then(|b| rect_of(doc, b)).or(inherited.crop_box),
            rotate: dict.get(b"Rotate").ok().and_then(|r| number(doc, r)).map_or(inherited.rotate, |r| r as i64),
        };
        let kids = match dict.get(b"Kids").map(|k| resolve(doc, k)) {
            Ok(Object::Array(kids)) if !dict.has_type(b"Page") => Some(kids),
            _ => None,
        };
        match kids {
            Some(kids) => {
                let here = Rc::new(here);
                for kid in kids.iter().rev() {
                    if let Object::Reference(k) = kid {
                        stack.push((*k, Rc::clone(&here)));
                    }
                }
            }
            None => {
                let user_unit = dict
                    .get(b"UserUnit")
                    .ok()
                    .and_then(|u| number(doc, u))
                    .filter(|u| *u > 0.0 && *u < 75_000.0)
                    .unwrap_or(1.0);
                out.push(Page {
                    id,
                    resources_owner: here.resources_owner,
                    media_box: here.media_box,
                    crop_box: here.crop_box,
                    rotate: here.rotate.rem_euclid(360),
                    user_unit,
                });
            }
        }
    }
    out
}

/// Every indirect object that references each object (the trailer counts as `(0, 0)`).
pub(crate) fn referrers(doc: &Document) -> HashMap<ObjectId, Vec<ObjectId>> {
    fn walk(o: &Object, from: ObjectId, out: &mut HashMap<ObjectId, Vec<ObjectId>>, depth: usize) {
        if depth > 64 {
            return;
        }
        match o {
            Object::Reference(id) => {
                let v = out.entry(*id).or_default();
                if v.last() != Some(&from) && !v.contains(&from) {
                    v.push(from);
                }
            }
            Object::Array(a) => a.iter().for_each(|x| walk(x, from, out, depth + 1)),
            Object::Dictionary(d) => d.iter().for_each(|(_, x)| walk(x, from, out, depth + 1)),
            Object::Stream(s) => s.dict.iter().for_each(|(_, x)| walk(x, from, out, depth + 1)),
            _ => {}
        }
    }
    let mut out: HashMap<ObjectId, Vec<ObjectId>> = HashMap::new();
    for (id, o) in &doc.objects {
        walk(o, *id, &mut out, 0);
    }
    for (_, o) in doc.trailer.iter() {
        walk(o, (0, 0), &mut out, 0);
    }
    out
}

/// What the analysis learned.
#[derive(Debug, Default)]
pub(crate) struct Analysis {
    /// Largest drawn length of each image's x and y axis, in points (UserUnit applied).
    pub image_extent: HashMap<ObjectId, (f64, f64)>,
    /// Two-byte codes shown with each candidate CID font.
    pub font_codes: HashMap<ObjectId, BTreeSet<u16>>,
    /// Content owners (pages, forms, appearance streams) whose content was read completely.
    pub owners: HashSet<ObjectId>,
    /// Indirect resource dictionaries passed through on the way to an XObject or font.
    pub containers: HashSet<ObjectId>,
    /// Some content could not be read; glyph usage may be incomplete.
    pub failed: bool,
    pub referrers: HashMap<ObjectId, Vec<ObjectId>>,
}

impl Analysis {
    /// True when every path to `id` runs through analysed content.
    pub(crate) fn covered(&self, id: ObjectId) -> bool {
        let mut memo = HashMap::new();
        self.covered_inner(id, 0, &mut memo)
    }

    fn covered_inner(&self, id: ObjectId, depth: usize, memo: &mut HashMap<ObjectId, bool>) -> bool {
        if depth > 32 {
            return false;
        }
        if let Some(&v) = memo.get(&id) {
            return v;
        }
        memo.insert(id, false);
        let Some(refs) = self.referrers.get(&id) else { return false };
        let ok = !refs.is_empty()
            && refs.iter().all(|r| {
                self.owners.contains(r) || (self.containers.contains(r) && self.covered_inner(*r, depth + 1, memo))
            });
        memo.insert(id, ok);
        ok
    }

    /// Largest display extent of an image, when every use of it is known.
    pub(crate) fn display(&self, id: ObjectId) -> Option<(f64, f64)> {
        let e = *self.image_extent.get(&id)?;
        (e.0 > 0.0 && e.1 > 0.0 && self.covered(id)).then_some(e)
    }

    /// All glyphs a font shows are known.
    pub(crate) fn font_complete(&self, id: ObjectId) -> bool {
        !self.failed && self.covered(id)
    }
}

type Placements = Vec<(ObjectId, Matrix)>;

struct Walker<'a> {
    doc: &'a Document,
    cid_fonts: &'a HashSet<ObjectId>,
    cancel: &'a dyn Fn() -> bool,
    analysis: Analysis,
    forms: HashMap<ObjectId, Result<Rc<Placements>, ()>>,
    stack: Vec<ObjectId>,
    ops: u64,
}

/// Analyses the whole document. `cid_fonts` are the fonts whose glyph codes to collect.
pub(crate) fn analyze(doc: &Document, cid_fonts: &HashSet<ObjectId>, cancel: &dyn Fn() -> bool) -> Analysis {
    let mut w = Walker {
        doc,
        cid_fonts,
        cancel,
        analysis: Analysis { referrers: referrers(doc), ..Analysis::default() },
        forms: HashMap::new(),
        stack: Vec::new(),
        ops: 0,
    };
    for page in pages(doc) {
        if cancel() {
            w.analysis.failed = true;
            break;
        }
        w.page(&page);
    }
    w.analysis
}

impl Walker<'_> {
    /// Resolves a resource entry, recording an indirect dictionary as a container.
    fn container(&mut self, o: &Object) -> Option<Dictionary> {
        match o {
            Object::Reference(id) => {
                self.analysis.containers.insert(*id);
                match self.doc.objects.get(id)? {
                    Object::Dictionary(d) => Some(d.clone()),
                    Object::Stream(s) => Some(s.dict.clone()),
                    _ => None,
                }
            }
            Object::Dictionary(d) => Some(d.clone()),
            _ => None,
        }
    }

    fn page(&mut self, page: &Page) {
        let doc = self.doc;
        let Some(dict) = doc.objects.get(&page.id).and_then(|o| o.as_dict().ok()) else {
            self.analysis.failed = true;
            return;
        };
        let resources = page
            .resources_owner
            .and_then(|owner| doc.objects.get(&owner))
            .and_then(|o| o.as_dict().ok())
            .and_then(|d| d.get(b"Resources").ok())
            .and_then(|r| self.container(r));
        let u = page.user_unit;
        let base = [u, 0.0, 0.0, u, 0.0, 0.0];
        let mut placements = Vec::new();
        let content = self.page_content(dict);
        let ok = match content {
            Some(content) => self.run(&content, resources.as_ref(), &mut placements).is_ok(),
            None => false,
        };
        if ok {
            self.analysis.owners.insert(page.id);
            if let Some(owner) = page.resources_owner {
                self.analysis.owners.insert(owner);
            }
        } else {
            self.analysis.failed = true;
        }
        self.record(&placements, &base);

        if let Ok(annots) = dict.get(b"Annots").map(|a| resolve(doc, a)).and_then(Object::as_array) {
            for annot in annots.iter().take(1 << 16) {
                self.annotation(annot, &base);
            }
        }
    }

    fn page_content(&mut self, page: &Dictionary) -> Option<Vec<u8>> {
        let doc = self.doc;
        let refs: Vec<&Object> = match page.get(b"Contents") {
            Err(_) => return Some(Vec::new()),
            Ok(Object::Array(a)) => a.iter().collect(),
            Ok(Object::Reference(id)) => match doc.objects.get(id) {
                Some(Object::Array(a)) => a.iter().collect(),
                _ => vec![page.get(b"Contents").ok()?],
            },
            Ok(Object::Null) => return Some(Vec::new()),
            Ok(_) => return None,
        };
        let mut out = Vec::new();
        for r in refs {
            let Object::Stream(s) = resolve(doc, r) else {
                if matches!(resolve(doc, r), Object::Null) {
                    continue;
                }
                return None;
            };
            let data = decode_stream(doc, s)?;
            if out.len() + data.len() > MAX_CONTENT_DECODED {
                return None;
            }
            out.extend_from_slice(&data);
            out.push(b'\n');
        }
        Some(out)
    }

    fn annotation(&mut self, annot: &Object, base: &Matrix) {
        let doc = self.doc;
        let Some(dict) = resolve(doc, annot).as_dict().ok() else { return };
        let Some(rect) = dict.get(b"Rect").ok().and_then(|r| rect_of(doc, r)) else { return };
        let Some(ap) = dict.get(b"AP").ok().map(|a| resolve(doc, a)).and_then(|a| a.as_dict().ok()) else { return };
        let mut forms = Vec::new();
        for key in [b"N".as_slice(), b"R", b"D"] {
            match ap.get(key) {
                Ok(Object::Reference(id)) => match doc.objects.get(id) {
                    Some(Object::Stream(_)) => forms.push(*id),
                    Some(Object::Dictionary(states)) => {
                        forms.extend(states.iter().filter_map(|(_, s)| s.as_reference().ok()));
                    }
                    _ => {}
                },
                Ok(Object::Dictionary(states)) => {
                    forms.extend(states.iter().filter_map(|(_, s)| s.as_reference().ok()));
                }
                _ => {}
            }
        }
        for id in forms {
            let Some(Object::Stream(s)) = doc.objects.get(&id) else { continue };
            let matrix = matrix_of(doc, &s.dict, b"Matrix");
            let Some(bbox) = s.dict.get(b"BBox").ok().and_then(|b| rect_of(doc, b)) else { continue };
            let Some(a) = fit(&bbox, &matrix, &rect) else { continue };
            if let Ok(placements) = self.form(id, None) {
                self.record(&placements, &mul(&mul(&matrix, &a), base));
            }
        }
    }

    fn record(&mut self, placements: &Placements, outer: &Matrix) {
        for (image, m) in placements {
            let m = mul(m, outer);
            if !finite(&m) {
                continue;
            }
            let x = (m[0] * m[0] + m[1] * m[1]).sqrt();
            let y = (m[2] * m[2] + m[3] * m[3]).sqrt();
            let e = self.analysis.image_extent.entry(*image).or_insert((0.0, 0.0));
            e.0 = e.0.max(x);
            e.1 = e.1.max(y);
        }
    }

    /// Placements inside a form, relative to its own space (before its `/Matrix`).
    fn form(&mut self, id: ObjectId, inherited: Option<&Dictionary>) -> Result<Rc<Placements>, ()> {
        let doc = self.doc;
        let Some(Object::Stream(s)) = doc.objects.get(&id) else { return Err(()) };
        let own_resources = s.dict.has(b"Resources");
        if own_resources && let Some(cached) = self.forms.get(&id) {
            return cached.clone();
        }
        if self.stack.contains(&id) || self.stack.len() >= MAX_FORM_DEPTH {
            self.analysis.failed = true;
            return Err(());
        }
        self.stack.push(id);
        let resources = match s.dict.get(b"Resources") {
            Ok(r) => self.container(r),
            Err(_) => inherited.cloned(),
        };
        let mut placements = Vec::new();
        let result = match decode_stream(doc, s) {
            Some(content) => self.run(&content, resources.as_ref(), &mut placements),
            None => Err(()),
        };
        self.stack.pop();
        let result = match result {
            Ok(()) => {
                self.analysis.owners.insert(id);
                Ok(Rc::new(placements))
            }
            Err(()) => {
                self.analysis.failed = true;
                Err(())
            }
        };
        if own_resources {
            self.forms.insert(id, result.clone());
        }
        result
    }

    fn sub_resource(&mut self, resources: Option<&Dictionary>, category: &[u8], name: &[u8]) -> Option<Object> {
        let category = resources?.get(category).ok()?.clone();
        let dict = self.container(&category)?;
        dict.get(name).ok().cloned()
    }

    fn run(&mut self, content: &[u8], resources: Option<&Dictionary>, out: &mut Placements) -> Result<(), ()> {
        let doc = self.doc;
        let mut lexer = Lexer::new(content);
        let mut operands = Vec::new();
        let mut ctm = IDENTITY;
        let mut font: Option<ObjectId> = None;
        let mut saved: Vec<(Matrix, Option<ObjectId>)> = Vec::new();
        while let Some(op) = lexer.next_op(&mut operands).map_err(|_| ())? {
            self.ops += 1;
            if self.ops > MAX_OPERATORS || (self.ops.is_multiple_of(65_536) && (self.cancel)()) {
                return Err(());
            }
            match op {
                b"q" => {
                    if saved.len() < MAX_GSTATE_DEPTH {
                        saved.push((ctm, font));
                    }
                }
                b"Q" => {
                    if let Some((m, f)) = saved.pop() {
                        ctm = m;
                        font = f;
                    }
                }
                b"cm" => {
                    if operands.len() >= 6 {
                        let v: Option<Vec<f64>> = operands[operands.len() - 6..].iter().map(Operand::num).collect();
                        if let Some(v) = v {
                            ctm = mul(&[v[0], v[1], v[2], v[3], v[4], v[5]], &ctm);
                        }
                    }
                }
                b"Do" => {
                    let Some(Operand::Name(name)) = operands.last() else { continue };
                    let Some(Object::Reference(xid)) = self.sub_resource(resources, b"XObject", name) else { continue };
                    let Some(Object::Stream(x)) = doc.objects.get(&xid) else { continue };
                    match x.dict.get(b"Subtype").and_then(Object::as_name) {
                        Ok(b"Image") => {
                            if out.len() < MAX_PLACEMENTS {
                                out.push((xid, ctm));
                            }
                        }
                        Ok(b"Form") => {
                            let matrix = matrix_of(doc, &x.dict, b"Matrix");
                            let inner = self.form(xid, resources)?;
                            let outer = mul(&matrix, &ctm);
                            for (image, m) in inner.iter() {
                                if out.len() >= MAX_PLACEMENTS {
                                    return Err(());
                                }
                                out.push((*image, mul(m, &outer)));
                            }
                        }
                        _ => {}
                    }
                }
                b"Tf" => {
                    if let Some(Operand::Name(name)) = operands.iter().rev().nth(1) {
                        font = match self.sub_resource(resources, b"Font", name) {
                            Some(Object::Reference(id)) => Some(id),
                            _ => None,
                        };
                    }
                }
                b"gs" => {
                    let Some(Operand::Name(name)) = operands.last() else { continue };
                    let Some(entry) = self.sub_resource(resources, b"ExtGState", name) else { continue };
                    let Some(gs) = self.container(&entry) else { continue };
                    if let Ok(Object::Array(f)) = gs.get(b"Font").map(|f| resolve(doc, f))
                        && let Some(Object::Reference(id)) = f.first()
                    {
                        font = Some(*id);
                    }
                    if let Ok(smask) = gs.get(b"SMask")
                        && let Some(smask) = self.container(smask)
                        && let Ok(Object::Reference(g)) = smask.get(b"G")
                        && let Some(Object::Stream(gs_form)) = doc.objects.get(g)
                    {
                        let matrix = matrix_of(doc, &gs_form.dict, b"Matrix");
                        let inner = self.form(*g, resources)?;
                        let outer = mul(&matrix, &ctm);
                        for (image, m) in inner.iter() {
                            if out.len() < MAX_PLACEMENTS {
                                out.push((*image, mul(m, &outer)));
                            }
                        }
                    }
                }
                b"Tj" | b"'" => {
                    if let Some(Operand::Str(s)) = operands.last() {
                        self.codes(font, s);
                    }
                }
                b"\"" => {
                    if let Some(Operand::Str(s)) = operands.last() {
                        self.codes(font, s);
                    }
                }
                b"TJ" => {
                    if let Some(Operand::Array(items)) = operands.last() {
                        for item in items {
                            if let Operand::Str(s) = item {
                                self.codes(font, s);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn codes(&mut self, font: Option<ObjectId>, s: &[u8]) {
        let Some(font) = font.filter(|f| self.cid_fonts.contains(f)) else { return };
        let set = self.analysis.font_codes.entry(font).or_default();
        for pair in s.chunks_exact(2) {
            set.insert(u16::from_be_bytes([pair[0], pair[1]]));
        }
    }
}

/// The matrix that maps a form's transformed bounding box onto an annotation rectangle.
fn fit(bbox: &[f64; 4], matrix: &Matrix, rect: &[f64; 4]) -> Option<Matrix> {
    let corners = [(bbox[0], bbox[1]), (bbox[2], bbox[1]), (bbox[0], bbox[3]), (bbox[2], bbox[3])];
    let pts: Vec<(f64, f64)> = corners
        .iter()
        .map(|&(x, y)| (x * matrix[0] + y * matrix[2] + matrix[4], x * matrix[1] + y * matrix[3] + matrix[5]))
        .collect();
    let (x0, x1) = pts.iter().fold((f64::MAX, f64::MIN), |(lo, hi), p| (lo.min(p.0), hi.max(p.0)));
    let (y0, y1) = pts.iter().fold((f64::MAX, f64::MIN), |(lo, hi), p| (lo.min(p.1), hi.max(p.1)));
    let (w, h) = (x1 - x0, y1 - y0);
    if w <= 1e-9 || h <= 1e-9 {
        return None;
    }
    let sx = (rect[2] - rect[0]) / w;
    let sy = (rect[3] - rect[1]) / h;
    let m = [sx, 0.0, 0.0, sy, rect[0] - x0 * sx, rect[1] - y0 * sy];
    finite(&m).then_some(m)
}

/// A content stream's decoded bytes (all filters generic), bounded.
pub(crate) fn decode_stream(doc: &Document, s: &lopdf::Stream) -> Option<Vec<u8>> {
    let chain = filters::chain(doc, &s.dict)?;
    if chain.is_empty() {
        return Some(s.content.clone());
    }
    filters::decode_all(&s.content, &chain, MAX_CONTENT_DECODED).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::{Stream, dictionary};

    /// One page drawing image `im` twice and a form that draws it once more, scaled.
    fn doc() -> (Document, ObjectId, ObjectId) {
        let mut doc = Document::with_version("1.7");
        let image = doc.add_object(Stream::new(
            dictionary! { "Type" => "XObject", "Subtype" => "Image", "Width" => 10, "Height" => 10, "BitsPerComponent" => 8, "ColorSpace" => "DeviceGray" },
            vec![0; 100],
        ));
        let form = doc.add_object(Stream::new(
            dictionary! { "Type" => "XObject", "Subtype" => "Form", "BBox" => vec![0.into(), 0.into(), 1.into(), 1.into()], "Matrix" => vec![2.into(), 0.into(), 0.into(), 2.into(), 0.into(), 0.into()], "Resources" => dictionary! { "XObject" => dictionary! { "I" => image } } },
            b"q 100 0 0 50 0 0 cm /I Do Q".to_vec(),
        ));
        let font = doc.add_object(dictionary! { "Type" => "Font", "Subtype" => "Type0" });
        let content = doc.add_object(Stream::new(
            dictionary! {},
            b"q 72 0 0 72 0 0 cm /Im Do Q q 0 144 -144 0 0 0 cm /Im Do Q /Fx Do BT /F1 12 Tf <00410042> Tj [<0043> 5 <0044>] TJ ET".to_vec(),
        ));
        let pages = doc.new_object_id();
        let page = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages, "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content,
            "Resources" => dictionary! { "XObject" => dictionary! { "Im" => image, "Fx" => form }, "Font" => dictionary! { "F1" => font } },
        });
        doc.objects.insert(
            pages,
            Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1 }),
        );
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
        doc.trailer.set("Root", catalog);
        (doc, image, font)
    }

    #[test]
    fn placements_fonts_and_coverage() {
        let (doc, image, font) = doc();
        let fonts: HashSet<ObjectId> = [font].into_iter().collect();
        let a = analyze(&doc, &fonts, &|| false);
        assert!(!a.failed);
        let (x, y) = a.display(image).unwrap();
        // The rotated placement draws the x axis 144 pt long; the form draws y at 50 * 2.
        assert!((x - 200.0).abs() < 1e-9, "{x}");
        assert!((y - 144.0).abs() < 1e-9, "{y}");
        assert_eq!(a.font_codes[&font].iter().copied().collect::<Vec<_>>(), [0x41, 0x42, 0x43, 0x44]);
        assert!(a.font_complete(font));
    }

    #[test]
    fn unknown_uses_block_resampling_and_subsetting() {
        let (mut doc, image, font) = doc();
        // A pattern's resources (never analysed) also use the image and font.
        doc.add_object(Stream::new(
            dictionary! { "PatternType" => 1, "Resources" => dictionary! { "XObject" => dictionary! { "I" => image }, "Font" => dictionary! { "F" => font } } },
            b"/I Do".to_vec(),
        ));
        let fonts: HashSet<ObjectId> = [font].into_iter().collect();
        let a = analyze(&doc, &fonts, &|| false);
        assert!(a.display(image).is_none());
        assert!(!a.font_complete(font));
    }

    #[test]
    fn broken_content_marks_failure() {
        let (mut doc, image, font) = doc();
        let content = doc.add_object(Stream::new(dictionary! { "Filter" => "FlateDecode" }, b"not deflate".to_vec()));
        let page = pages(&doc)[0].id;
        doc.get_object_mut(page).unwrap().as_dict_mut().unwrap().set("Contents", content);
        let fonts: HashSet<ObjectId> = [font].into_iter().collect();
        let a = analyze(&doc, &fonts, &|| false);
        assert!(a.failed);
        assert!(!a.font_complete(font));
        let _ = image;
    }

    #[test]
    fn fit_maps_bbox_to_rect() {
        let m = fit(&[0.0, 0.0, 10.0, 20.0], &IDENTITY, &[100.0, 100.0, 120.0, 140.0]).unwrap();
        assert_eq!(m, [2.0, 0.0, 0.0, 2.0, 100.0, 100.0]);
        assert!(fit(&[0.0, 0.0, 0.0, 0.0], &IDENTITY, &[0.0, 0.0, 1.0, 1.0]).is_none());
    }

    #[test]
    fn cyclic_page_tree_terminates() {
        let mut doc = Document::with_version("1.7");
        let pages_id = doc.new_object_id();
        doc.objects
            .insert(pages_id, Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => vec![pages_id.into()] }));
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", catalog);
        assert!(pages(&doc).is_empty());
    }
}
