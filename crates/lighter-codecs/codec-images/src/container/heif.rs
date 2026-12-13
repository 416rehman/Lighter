//! HEIF still-image containers (AVIF and HEIC): parsing into an item model and writing it back
//! with every item's data laid out in one `mdat`.
//!
//! Rewriting the whole file is what makes metadata removal actually shrink it: `iloc` offsets are
//! recomputed, removed items lose their data, and `idat` contents move into `mdat`.

use std::collections::HashMap;

use lighter_plugin_sdk::CodecError;

/// Most items one file may declare; real files have a few hundred at most (tiles, thumbnails,
/// auxiliary images, metadata).
const MAX_ITEMS: usize = 1 << 16;

/// `uuid` box type of a C2PA manifest store in ISO BMFF files.
pub(crate) const C2PA_UUID: [u8; 16] =
    [0xD8, 0xFE, 0xC3, 0xD6, 0x1B, 0x0E, 0x48, 0x3C, 0x92, 0x97, 0x58, 0x28, 0x87, 0x7E, 0xC4, 0x81];

/// One item: an image, a tile, an alpha plane, Exif or XMP.
#[derive(Debug, Clone)]
pub(crate) struct Item {
    pub id: u32,
    pub kind: [u8; 4],
    /// infe bytes after the item type (name, content type, …), written back verbatim.
    pub infe_tail: Vec<u8>,
    pub infe_flags: u32,
    pub protection_index: u16,
    pub data: Vec<u8>,
}

impl Item {
    /// The MIME content type of a `mime` item.
    pub(crate) fn content_type(&self) -> Option<&[u8]> {
        if &self.kind != b"mime" {
            return None;
        }
        let name_end = self.infe_tail.iter().position(|&b| b == 0)?;
        let rest = &self.infe_tail[name_end + 1..];
        let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
        Some(&rest[..end])
    }

    pub(crate) fn is_exif(&self) -> bool {
        &self.kind == b"Exif"
    }

    pub(crate) fn is_xmp(&self) -> bool {
        self.content_type().is_some_and(|t| t == b"application/rdf+xml")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reference {
    pub kind: [u8; 4],
    pub from: u32,
    pub to: Vec<u32>,
}

/// A parsed HEIF file.
#[derive(Debug, Clone)]
pub(crate) struct Heif {
    ftyp: Vec<u8>,
    hdlr: Vec<u8>,
    pub primary: u32,
    pub items: Vec<Item>,
    /// Raw property boxes of `ipco`; association index `n` refers to `properties[n - 1]`.
    pub properties: Vec<Vec<u8>>,
    /// Item → (essential, 1-based property index).
    pub associations: Vec<Association>,
    pub references: Vec<Reference>,
    /// Other boxes inside `meta` (dinf, grpl, …), kept verbatim.
    other_meta: Vec<Vec<u8>>,
}

struct BoxRef<'a> {
    kind: [u8; 4],
    /// Whole box including header.
    raw: &'a [u8],
    /// Payload after the header.
    body: &'a [u8],
}

fn corrupt(what: &str) -> CodecError {
    CodecError::Corrupt(format!("HEIF container: {what}"))
}

fn boxes(data: &[u8]) -> Result<Vec<BoxRef<'_>>, CodecError> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at < data.len() {
        let head = data.get(at..at + 8).ok_or_else(|| corrupt("truncated box header"))?;
        let mut size = u64::from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]));
        let kind = [head[4], head[5], head[6], head[7]];
        let mut header = 8usize;
        if size == 1 {
            let large = data.get(at + 8..at + 16).ok_or_else(|| corrupt("truncated box header"))?;
            size = u64::from_be_bytes(large.try_into().expect("8 bytes"));
            header = 16;
        } else if size == 0 {
            size = (data.len() - at) as u64;
        }
        let end = at
            .checked_add(usize::try_from(size).map_err(|_| corrupt("box too large"))?)
            .ok_or_else(|| corrupt("box too large"))?;
        if size < header as u64 || end > data.len() {
            return Err(corrupt(&format!("box {} is truncated", String::from_utf8_lossy(&kind))));
        }
        out.push(BoxRef { kind, raw: &data[at..end], body: &data[at + header..end] });
        at = end;
    }
    Ok(out)
}

struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0 }
    }

    fn bytes(&mut self, n: usize) -> Result<&'a [u8], CodecError> {
        let s = self.data.get(self.at..self.at + n).ok_or_else(|| corrupt("truncated box"))?;
        self.at += n;
        Ok(s)
    }

    fn uint(&mut self, n: usize) -> Result<u64, CodecError> {
        Ok(self.bytes(n)?.iter().fold(0u64, |acc, &b| (acc << 8) | u64::from(b)))
    }

    fn u8(&mut self) -> Result<u8, CodecError> {
        Ok(self.bytes(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, CodecError> {
        Ok(self.uint(2)? as u16)
    }

    fn u32(&mut self) -> Result<u32, CodecError> {
        Ok(self.uint(4)? as u32)
    }

    fn full_header(&mut self) -> Result<(u8, u32), CodecError> {
        let v = self.u32()?;
        Ok(((v >> 24) as u8, v & 0x00FF_FFFF))
    }

    fn rest(&self) -> &'a [u8] {
        &self.data[self.at.min(self.data.len())..]
    }
}

struct Extent {
    offset: u64,
    length: u64,
}

struct Location {
    id: u32,
    method: u8,
    base: u64,
    extents: Vec<Extent>,
}

/// An `infe` entry: item id, type, the rest of the entry (name, content type), flags and
/// protection index.
type InfoEntry = (u32, [u8; 4], Vec<u8>, u32, u16);
/// An `ipma` entry: item id and its (essential, property index) pairs.
type Association = (u32, Vec<(bool, u16)>);

impl Heif {
    /// Parses a still-image HEIF. Image sequences (`moov`) are refused: their sample tables
    /// point into `mdat` and are left untouched by this model.
    pub(crate) fn parse(data: &[u8]) -> Result<Self, CodecError> {
        let top = boxes(data)?;
        let ftyp = top.iter().find(|b| &b.kind == b"ftyp").ok_or_else(|| corrupt("missing ftyp"))?;
        if top.iter().any(|b| &b.kind == b"moov") {
            return Err(CodecError::Unsupported("HEIF image sequences are kept as they are".into()));
        }
        let meta = top.iter().find(|b| &b.kind == b"meta").ok_or_else(|| corrupt("missing meta"))?;
        let mut r = Reader::new(meta.body);
        r.full_header()?;
        let children = boxes(r.rest())?;

        let mut hdlr = Vec::new();
        let mut primary = None;
        let mut infos: Vec<InfoEntry> = Vec::new();
        let mut locations = Vec::new();
        let mut idat: &[u8] = &[];
        let mut properties = Vec::new();
        let mut associations: Vec<Association> = Vec::new();
        let mut references = Vec::new();
        let mut other_meta = Vec::new();
        for child in &children {
            match &child.kind {
                b"hdlr" => hdlr = child.raw.to_vec(),
                b"pitm" => {
                    let mut r = Reader::new(child.body);
                    let (v, _) = r.full_header()?;
                    primary = Some(if v == 0 { u32::from(r.u16()?) } else { r.u32()? });
                }
                b"iinf" => infos = parse_iinf(child.body)?,
                b"iloc" => locations = parse_iloc(child.body)?,
                b"idat" => idat = child.body,
                b"iref" => references = parse_iref(child.body)?,
                b"iprp" => {
                    for p in boxes(child.body)? {
                        match &p.kind {
                            b"ipco" => properties = boxes(p.body)?.iter().map(|b| b.raw.to_vec()).collect(),
                            b"ipma" => associations.extend(parse_ipma(p.body)?),
                            _ => {}
                        }
                    }
                }
                _ => other_meta.push(child.raw.to_vec()),
            }
        }
        let primary = primary.ok_or_else(|| corrupt("missing primary item"))?;
        if infos.len() > MAX_ITEMS {
            return Err(CodecError::LimitExceeded(format!("HEIF file declares more than {MAX_ITEMS} items")));
        }
        let mut by_id: HashMap<u32, &Location> = HashMap::with_capacity(locations.len());
        for loc in &locations {
            by_id.entry(loc.id).or_insert(loc);
        }
        // Extents may overlap, so a small file could otherwise make every item a copy of the
        // whole file. Real files store each byte once; twice the input is generous.
        let mut budget = data.len().saturating_mul(2).saturating_add(1 << 20);
        let mut items = Vec::with_capacity(infos.len());
        for (id, kind, infe_tail, infe_flags, protection_index) in infos {
            let data = match by_id.get(&id) {
                Some(loc) => gather(loc, data, idat, &mut budget)?,
                None => Vec::new(),
            };
            items.push(Item { id, kind, infe_tail, infe_flags, protection_index, data });
        }
        if !items.iter().any(|i| i.id == primary) {
            return Err(corrupt("primary item is not declared"));
        }
        Ok(Self { ftyp: ftyp.raw.to_vec(), hdlr, primary, items, properties, associations, references, other_meta })
    }

    pub(crate) fn item(&self, id: u32) -> Option<&Item> {
        self.items.iter().find(|i| i.id == id)
    }

    /// Property boxes associated with `id`, in association order.
    pub(crate) fn item_properties(&self, id: u32) -> Vec<&[u8]> {
        self.associations
            .iter()
            .filter(|(item, _)| *item == id)
            .flat_map(|(_, list)| list.iter())
            .filter_map(|&(_, index)| self.properties.get(usize::from(index).checked_sub(1)?).map(Vec::as_slice))
            .collect()
    }

    /// The payload (after the box header and, for full boxes, not including the version) of the
    /// first property of type `kind` associated with `id`.
    pub(crate) fn property(&self, id: u32, kind: &[u8; 4]) -> Option<&[u8]> {
        self.item_properties(id).into_iter().find(|p| p.len() >= 8 && &p[4..8] == kind).map(|p| &p[8..])
    }

    /// Items that `id` references with `kind` (e.g. `dimg` tiles of a grid).
    pub(crate) fn references_from(&self, id: u32, kind: &[u8; 4]) -> Vec<u32> {
        self.references.iter().filter(|r| r.from == id && &r.kind == kind).flat_map(|r| r.to.iter().copied()).collect()
    }

    /// Items that reference `id` with `kind` (e.g. `auxl` alpha planes, `cdsc` metadata).
    pub(crate) fn references_to(&self, id: u32, kind: &[u8; 4]) -> Vec<u32> {
        self.references.iter().filter(|r| &r.kind == kind && r.to.contains(&id)).map(|r| r.from).collect()
    }

    /// The alpha plane item of `id`, if any.
    pub(crate) fn alpha_of(&self, id: u32) -> Option<u32> {
        self.references_to(id, b"auxl").into_iter().find(|&aux| {
            self.property(aux, b"auxC").is_some_and(|p| {
                let urn = &p[4.min(p.len())..];
                urn.starts_with(b"urn:mpeg:mpegB:cicp:systems:auxiliary:alpha")
                    || urn.starts_with(b"urn:mpeg:hevc:2015:auxid:1")
            })
        })
    }

    /// The Exif payload (TIFF structure) and XMP packet of the file.
    pub(crate) fn metadata(&self) -> (Option<&[u8]>, Option<&[u8]>) {
        let exif = self.items.iter().find(|i| i.is_exif()).and_then(|i| {
            let offset = u32::from_be_bytes(i.data.get(..4)?.try_into().ok()?) as usize;
            i.data.get(4 + offset..)
        });
        let xmp = self.items.iter().find(|i| i.is_xmp()).map(|i| i.data.as_slice());
        (exif, xmp)
    }

    /// The ICC profile attached to the primary item.
    pub(crate) fn icc(&self) -> Option<&[u8]> {
        self.item_properties(self.primary).into_iter().find_map(|p| {
            (p.len() >= 12 && &p[4..8] == b"colr" && (&p[8..12] == b"prof" || &p[8..12] == b"rICC")).then(|| &p[12..])
        })
    }

    /// nclx colour description of `id`: (primaries, transfer, matrix, full range).
    pub(crate) fn nclx(&self, id: u32) -> Option<(u16, u16, u16, bool)> {
        self.item_properties(id).into_iter().find_map(|p| {
            if p.len() >= 19 && &p[4..8] == b"colr" && &p[8..12] == b"nclx" {
                let rd = |at: usize| u16::from_be_bytes([p[at], p[at + 1]]);
                Some((rd(12), rd(14), rd(16), p[18] & 0x80 != 0))
            } else {
                None
            }
        })
    }

    /// Removes Exif and XMP items and everything that points at them.
    pub(crate) fn strip_metadata(&mut self) -> bool {
        let removed: Vec<u32> = self.items.iter().filter(|i| i.is_exif() || i.is_xmp()).map(|i| i.id).collect();
        if removed.is_empty() {
            return false;
        }
        self.remove_items(&removed);
        true
    }

    fn remove_items(&mut self, ids: &[u32]) {
        self.items.retain(|i| !ids.contains(&i.id));
        self.associations.retain(|(id, _)| !ids.contains(id));
        for r in &mut self.references {
            r.to.retain(|id| !ids.contains(id));
        }
        self.references.retain(|r| !ids.contains(&r.from) && !r.to.is_empty());
    }

    /// Attaches an ICC profile to the primary item, replacing an existing one.
    pub(crate) fn set_icc(&mut self, icc: &[u8]) {
        let mut body = b"prof".to_vec();
        body.extend_from_slice(icc);
        let prop = make_box(b"colr", &body);
        let primary = self.primary;
        let existing = self.associations.iter().filter(|(id, _)| *id == primary).flat_map(|(_, l)| l.iter()).find_map(
            |&(_, idx)| {
                let p = self.properties.get(usize::from(idx).checked_sub(1)?)?;
                (p.len() >= 12 && &p[4..8] == b"colr" && (&p[8..12] == b"prof" || &p[8..12] == b"rICC")).then_some(idx)
            },
        );
        match existing {
            Some(idx) => self.properties[usize::from(idx) - 1] = prop,
            None => {
                self.properties.push(prop);
                let index = self.properties.len() as u16;
                self.associate(primary, index, false);
            }
        }
    }

    fn associate(&mut self, item: u32, index: u16, essential: bool) {
        match self.associations.iter_mut().find(|(id, _)| *id == item) {
            Some((_, list)) => list.push((essential, index)),
            None => self.associations.push((item, vec![(essential, index)])),
        }
    }

    /// Adds Exif (TIFF structure) and XMP items describing the primary image.
    pub(crate) fn add_metadata(&mut self, exif: Option<&[u8]>, xmp: Option<&[u8]>) {
        let mut next = self.items.iter().map(|i| i.id).max().unwrap_or(0) + 1;
        if let Some(exif) = exif {
            let mut data = vec![0, 0, 0, 0];
            data.extend_from_slice(exif);
            self.items.push(Item {
                id: next,
                kind: *b"Exif",
                infe_tail: vec![0],
                infe_flags: 0,
                protection_index: 0,
                data,
            });
            self.references.push(Reference { kind: *b"cdsc", from: next, to: vec![self.primary] });
            next += 1;
        }
        if let Some(xmp) = xmp {
            let mut tail = vec![0];
            tail.extend_from_slice(b"application/rdf+xml\0");
            self.items.push(Item {
                id: next,
                kind: *b"mime",
                infe_tail: tail,
                infe_flags: 0,
                protection_index: 0,
                data: xmp.to_vec(),
            });
            self.references.push(Reference { kind: *b"cdsc", from: next, to: vec![self.primary] });
        }
    }

    /// Serializes the model: ftyp, meta, mdat.
    pub(crate) fn write(&self) -> Vec<u8> {
        let meta_len = self.meta(0).len();
        let mdat_header = 8;
        let data_start = (self.ftyp.len() + meta_len + mdat_header) as u64;
        let meta = self.meta(data_start);
        debug_assert_eq!(meta.len(), meta_len);
        let payload: usize = self.items.iter().map(|i| i.data.len()).sum();
        let mut out = Vec::with_capacity(self.ftyp.len() + meta.len() + mdat_header + payload);
        out.extend_from_slice(&self.ftyp);
        out.extend_from_slice(&meta);
        out.extend_from_slice(&((payload + mdat_header) as u32).to_be_bytes());
        out.extend_from_slice(b"mdat");
        for item in &self.items {
            out.extend_from_slice(&item.data);
        }
        out
    }

    fn meta(&self, data_start: u64) -> Vec<u8> {
        let wide_ids = self.items.iter().any(|i| i.id > 0xFFFF) || self.primary > 0xFFFF;
        let mut body = vec![0, 0, 0, 0];
        body.extend_from_slice(&self.hdlr);
        // pitm
        let mut pitm = Vec::new();
        if wide_ids {
            pitm.extend_from_slice(&[1, 0, 0, 0]);
            pitm.extend_from_slice(&self.primary.to_be_bytes());
        } else {
            pitm.extend_from_slice(&[0, 0, 0, 0]);
            pitm.extend_from_slice(&(self.primary as u16).to_be_bytes());
        }
        body.extend_from_slice(&make_box(b"pitm", &pitm));
        // iloc: offset_size 4, length_size 4, base_offset_size 0.
        let mut iloc = vec![if wide_ids { 2 } else { 0 }, 0, 0, 0, 0x44, 0x00];
        if wide_ids {
            iloc.extend_from_slice(&(self.items.len() as u32).to_be_bytes());
        } else {
            iloc.extend_from_slice(&(self.items.len() as u16).to_be_bytes());
        }
        let mut offset = data_start;
        for item in &self.items {
            if wide_ids {
                iloc.extend_from_slice(&item.id.to_be_bytes());
                iloc.extend_from_slice(&0u16.to_be_bytes());
            } else {
                iloc.extend_from_slice(&(item.id as u16).to_be_bytes());
            }
            iloc.extend_from_slice(&0u16.to_be_bytes());
            if item.data.is_empty() {
                iloc.extend_from_slice(&0u16.to_be_bytes());
            } else {
                iloc.extend_from_slice(&1u16.to_be_bytes());
                iloc.extend_from_slice(&(offset as u32).to_be_bytes());
                iloc.extend_from_slice(&(item.data.len() as u32).to_be_bytes());
            }
            offset += item.data.len() as u64;
        }
        body.extend_from_slice(&make_box(b"iloc", &iloc));
        // iinf
        let mut iinf = vec![if self.items.len() > 0xFFFF { 1 } else { 0 }, 0, 0, 0];
        if self.items.len() > 0xFFFF {
            iinf.extend_from_slice(&(self.items.len() as u32).to_be_bytes());
        } else {
            iinf.extend_from_slice(&(self.items.len() as u16).to_be_bytes());
        }
        for item in &self.items {
            let mut infe = Vec::new();
            let v3 = item.id > 0xFFFF;
            infe.push(if v3 { 3 } else { 2 });
            infe.extend_from_slice(&item.infe_flags.to_be_bytes()[1..]);
            if v3 {
                infe.extend_from_slice(&item.id.to_be_bytes());
            } else {
                infe.extend_from_slice(&(item.id as u16).to_be_bytes());
            }
            infe.extend_from_slice(&item.protection_index.to_be_bytes());
            infe.extend_from_slice(&item.kind);
            infe.extend_from_slice(&item.infe_tail);
            iinf.extend_from_slice(&make_box(b"infe", &infe));
        }
        body.extend_from_slice(&make_box(b"iinf", &iinf));
        // iref
        if !self.references.is_empty() {
            let wide = wide_ids;
            let mut iref = vec![u8::from(wide), 0, 0, 0];
            for r in &self.references {
                let mut b = Vec::new();
                let id = |b: &mut Vec<u8>, v: u32| {
                    if wide {
                        b.extend_from_slice(&v.to_be_bytes());
                    } else {
                        b.extend_from_slice(&(v as u16).to_be_bytes());
                    }
                };
                id(&mut b, r.from);
                b.extend_from_slice(&(r.to.len() as u16).to_be_bytes());
                for &t in &r.to {
                    id(&mut b, t);
                }
                iref.extend_from_slice(&make_box(&r.kind, &b));
            }
            body.extend_from_slice(&make_box(b"iref", &iref));
        }
        // iprp
        let mut ipco = Vec::new();
        for p in &self.properties {
            ipco.extend_from_slice(p);
        }
        let large_index = self.properties.len() > 127;
        let mut ipma = vec![u8::from(wide_ids), 0, 0, u8::from(large_index)];
        let live: Vec<&(u32, Vec<(bool, u16)>)> =
            self.associations.iter().filter(|(id, _)| self.item(*id).is_some()).collect();
        ipma.extend_from_slice(&(live.len() as u32).to_be_bytes());
        for (id, list) in live {
            if wide_ids {
                ipma.extend_from_slice(&id.to_be_bytes());
            } else {
                ipma.extend_from_slice(&(*id as u16).to_be_bytes());
            }
            ipma.push(list.len() as u8);
            for &(essential, index) in list {
                if large_index {
                    ipma.extend_from_slice(&((u16::from(essential) << 15) | index).to_be_bytes());
                } else {
                    ipma.push((u8::from(essential) << 7) | index as u8);
                }
            }
        }
        let mut iprp = make_box(b"ipco", &ipco);
        iprp.extend_from_slice(&make_box(b"ipma", &ipma));
        body.extend_from_slice(&make_box(b"iprp", &iprp));
        for other in &self.other_meta {
            body.extend_from_slice(other);
        }
        make_box(b"meta", &body)
    }
}

/// A `grid` derived image: tiles laid out in rows, cropped to the output size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Grid {
    pub rows: u32,
    pub columns: u32,
    pub width: u32,
    pub height: u32,
}

impl Heif {
    /// `ispe` dimensions of `id`.
    pub(crate) fn ispe(&self, id: u32) -> Option<(u32, u32)> {
        let p = self.property(id, b"ispe")?;
        let rd = |at: usize| p.get(at..at + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
        Some((rd(4)?, rd(8)?))
    }

    /// The grid description of a `grid` item.
    pub(crate) fn grid(&self, id: u32) -> Result<Grid, CodecError> {
        let item = self.item(id).ok_or_else(|| corrupt("grid item is missing"))?;
        let d = &item.data;
        if d.len() < 8 || d[0] != 0 {
            return Err(corrupt("grid item is malformed"));
        }
        let wide = d[1] & 1 != 0;
        let (rows, columns) = (u32::from(d[2]) + 1, u32::from(d[3]) + 1);
        let (width, height) = if wide {
            let b = d.get(4..12).ok_or_else(|| corrupt("grid item is truncated"))?;
            (u32::from_be_bytes([b[0], b[1], b[2], b[3]]), u32::from_be_bytes([b[4], b[5], b[6], b[7]]))
        } else {
            (u32::from(u16::from_be_bytes([d[4], d[5]])), u32::from(u16::from_be_bytes([d[6], d[7]])))
        };
        Ok(Grid { rows, columns, width, height })
    }

    /// The tiles of the `grid` item `id` in raster order, checked so that decoding them is
    /// bounded: every tile is a coded item of type `coded` (no nested grids, so no reference
    /// cycles), and where tiles declare their size (`ispe`), they share it, cover the grid and
    /// overshoot it by less than one tile per direction.
    pub(crate) fn grid_tiles(&self, id: u32, coded: &[u8; 4]) -> Result<(Grid, Vec<&Item>), CodecError> {
        let grid = self.grid(id)?;
        crate::limits::check_dimensions(grid.width, grid.height)?;
        let ids = self.references_from(id, b"dimg");
        if ids.len() != (grid.rows * grid.columns) as usize {
            return Err(corrupt("grid has the wrong number of tiles"));
        }
        let index: HashMap<u32, &Item> = self.items.iter().rev().map(|i| (i.id, i)).collect();
        let mut tiles = Vec::with_capacity(ids.len());
        let mut size: Option<(u32, u32)> = None;
        let mut sizes: HashMap<u32, Option<(u32, u32)>> = HashMap::new();
        for tile in ids {
            let item = *index.get(&tile).ok_or_else(|| corrupt("grid tile is missing"))?;
            if &item.kind != coded {
                return Err(CodecError::Unsupported(format!(
                    "grid tiles of type '{}' are not supported",
                    String::from_utf8_lossy(&item.kind).trim()
                )));
            }
            let declared = *sizes.entry(tile).or_insert_with(|| self.ispe(tile));
            if let Some(s) = declared {
                match size {
                    None => grid_fits(&grid, s.0, s.1)?,
                    Some(first) if first != s => return Err(corrupt("grid tiles differ in size")),
                    Some(_) => {}
                }
                size = Some(s);
            }
            tiles.push(item);
        }
        Ok((grid, tiles))
    }

    /// Clean-aperture crop `[x, y, w, h]` (if any) and the EXIF orientation equivalent to the
    /// `irot`/`imir` transforms of `id`, for an image of `width`×`height` before transforms.
    pub(crate) fn transforms(&self, id: u32, width: u32, height: u32) -> Result<(Option<[u32; 4]>, u8), CodecError> {
        let mut orientation = 1;
        let mut crop = None;
        for p in self.item_properties(id) {
            if p.len() < 8 {
                continue;
            }
            let body = &p[8..];
            match &p[4..8] {
                b"irot" if !body.is_empty() => {
                    orientation = crate::orient::compose(orientation, crate::orient::from_heif(body[0] & 3, None))
                }
                b"imir" if !body.is_empty() => {
                    orientation = crate::orient::compose(orientation, crate::orient::from_heif(0, Some(body[0] & 1)));
                }
                b"clap" if body.len() >= 32 => {
                    let n =
                        |i: usize| i32::from_be_bytes([body[i * 4], body[i * 4 + 1], body[i * 4 + 2], body[i * 4 + 3]]);
                    let ratio =
                        |num: i32, den: i32| if den == 0 { None } else { Some(f64::from(num) / f64::from(den)) };
                    let bad = || corrupt("clean aperture is invalid");
                    // Widths and heights are unsigned; offsets are signed.
                    let cw = ratio(n(0), n(1)).ok_or_else(bad)?;
                    let ch = ratio(n(2), n(3)).ok_or_else(bad)?;
                    let ox = ratio(n(4), n(5)).ok_or_else(bad)?;
                    let oy = ratio(n(6), n(7)).ok_or_else(bad)?;
                    let x0 = ox + (f64::from(width) - cw) / 2.0;
                    let y0 = oy + (f64::from(height) - ch) / 2.0;
                    let ints = [x0, y0, cw, ch];
                    if ints.iter().any(|v| v.fract().abs() > 1e-6 || *v < 0.0)
                        || x0 + cw > f64::from(width)
                        || y0 + ch > f64::from(height)
                        || cw < 1.0
                        || ch < 1.0
                    {
                        return Err(bad());
                    }
                    crop = Some([x0 as u32, y0 as u32, cw as u32, ch as u32]);
                }
                _ => {}
            }
        }
        Ok((crop, orientation))
    }
}

/// True when a top-level `uuid` box holds a C2PA manifest store. [`Heif::write`] keeps only
/// `ftyp`, `meta` and `mdat`, so a rewrite drops it.
/// Checks that `tw`×`th` tiles cover `grid` and overshoot it by less than one tile per
/// direction, which bounds the decoded tile area to under four times the image.
pub(crate) fn grid_fits(grid: &Grid, tw: u32, th: u32) -> Result<(), CodecError> {
    let (tw, th) = (u64::from(tw), u64::from(th));
    let (cols, rows) = (u64::from(grid.columns), u64::from(grid.rows));
    let (w, h) = (u64::from(grid.width), u64::from(grid.height));
    if tw == 0 || th == 0 || tw * cols < w || th * rows < h {
        return Err(corrupt("grid tiles do not cover the image"));
    }
    if (cols - 1) * tw >= w || (rows - 1) * th >= h {
        return Err(corrupt("grid tiles extend far beyond the image"));
    }
    Ok(())
}

pub(crate) fn has_c2pa_box(data: &[u8]) -> bool {
    boxes(data).is_ok_and(|top| top.iter().any(|b| &b.kind == b"uuid" && b.body.starts_with(&C2PA_UUID)))
}

pub(crate) fn make_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(body.len() + 8);
    v.extend_from_slice(&((body.len() + 8) as u32).to_be_bytes());
    v.extend_from_slice(kind);
    v.extend_from_slice(body);
    v
}

/// Copies an item's extents out of the file or `idat`, charging them to `budget`.
fn gather(loc: &Location, file: &[u8], idat: &[u8], budget: &mut usize) -> Result<Vec<u8>, CodecError> {
    let source = match loc.method {
        0 => file,
        1 => idat,
        _ => {
            return Err(CodecError::Unsupported(
                "HEIF items stored as offsets into other items are not supported".into(),
            ));
        }
    };
    let mut out = Vec::new();
    for e in &loc.extents {
        let start = loc.base.checked_add(e.offset).ok_or_else(|| corrupt("item offset overflows"))?;
        let start = usize::try_from(start).map_err(|_| corrupt("item offset out of range"))?;
        let end = if e.length == 0 {
            source.len()
        } else {
            start
                .checked_add(usize::try_from(e.length).map_err(|_| corrupt("item length out of range"))?)
                .ok_or_else(|| corrupt("item length overflows"))?
        };
        let part =
            source.get(start..end).ok_or_else(|| corrupt(&format!("item {} data lies outside the file", loc.id)))?;
        *budget =
            budget.checked_sub(part.len()).ok_or_else(|| corrupt("item data overlaps far more than it should"))?;
        out.try_reserve(part.len()).map_err(|_| CodecError::LimitExceeded("HEIF item is too large".into()))?;
        out.extend_from_slice(part);
    }
    Ok(out)
}

fn parse_iinf(body: &[u8]) -> Result<Vec<InfoEntry>, CodecError> {
    let mut r = Reader::new(body);
    let (v, _) = r.full_header()?;
    if v == 0 {
        r.u16()?;
    } else {
        r.u32()?;
    }
    let mut out = Vec::new();
    for infe in boxes(r.rest())? {
        if &infe.kind != b"infe" {
            continue;
        }
        let mut r = Reader::new(infe.body);
        let (v, flags) = r.full_header()?;
        if v < 2 {
            return Err(CodecError::Unsupported("HEIF item info version 0/1 is not supported".into()));
        }
        let id = if v == 2 { u32::from(r.u16()?) } else { r.u32()? };
        let protection = r.u16()?;
        let kind: [u8; 4] = r.bytes(4)?.try_into().expect("4 bytes");
        if protection != 0 {
            return Err(CodecError::Unsupported("protected (encrypted) HEIF items are not supported".into()));
        }
        out.push((id, kind, r.rest().to_vec(), flags, protection));
    }
    Ok(out)
}

fn parse_iloc(body: &[u8]) -> Result<Vec<Location>, CodecError> {
    let mut r = Reader::new(body);
    let (v, _) = r.full_header()?;
    if v > 2 {
        return Err(CodecError::Unsupported(format!("HEIF iloc version {v} is not supported")));
    }
    let sizes = r.u16()?;
    let offset_size = usize::from(sizes >> 12);
    let length_size = usize::from((sizes >> 8) & 0xF);
    let base_size = usize::from((sizes >> 4) & 0xF);
    let index_size = if v > 0 { usize::from(sizes & 0xF) } else { 0 };
    let count = if v < 2 { u32::from(r.u16()?) } else { r.u32()? };
    let mut out = Vec::with_capacity(count.min(4096) as usize);
    for _ in 0..count {
        let id = if v < 2 { u32::from(r.u16()?) } else { r.u32()? };
        let method = if v > 0 { (r.u16()? & 0xF) as u8 } else { 0 };
        let data_ref = r.u16()?;
        if data_ref != 0 {
            return Err(CodecError::Unsupported("HEIF items in external files are not supported".into()));
        }
        let base = r.uint(base_size)?;
        let extent_count = r.u16()?;
        let mut extents = Vec::with_capacity(usize::from(extent_count).min(1024));
        for _ in 0..extent_count {
            r.uint(index_size)?;
            let offset = r.uint(offset_size)?;
            let length = r.uint(length_size)?;
            extents.push(Extent { offset, length });
        }
        out.push(Location { id, method, base, extents });
    }
    Ok(out)
}

fn parse_iref(body: &[u8]) -> Result<Vec<Reference>, CodecError> {
    let mut r = Reader::new(body);
    let (v, _) = r.full_header()?;
    let mut out = Vec::new();
    for b in boxes(r.rest())? {
        let mut r = Reader::new(b.body);
        let id =
            |r: &mut Reader<'_>| -> Result<u32, CodecError> { if v == 0 { Ok(u32::from(r.u16()?)) } else { r.u32() } };
        let from = id(&mut r)?;
        let n = r.u16()?;
        let mut to = Vec::with_capacity(usize::from(n));
        for _ in 0..n {
            to.push(id(&mut r)?);
        }
        out.push(Reference { kind: b.kind, from, to });
    }
    Ok(out)
}

fn parse_ipma(body: &[u8]) -> Result<Vec<Association>, CodecError> {
    let mut r = Reader::new(body);
    let (v, flags) = r.full_header()?;
    let count = r.u32()?;
    let mut out = Vec::with_capacity(count.min(4096) as usize);
    for _ in 0..count {
        let id = if v < 1 { u32::from(r.u16()?) } else { r.u32()? };
        let n = r.u8()?;
        let mut list = Vec::with_capacity(usize::from(n));
        for _ in 0..n {
            if flags & 1 == 1 {
                let x = r.u16()?;
                list.push((x & 0x8000 != 0, x & 0x7FFF));
            } else {
                let x = r.u8()?;
                list.push((x & 0x80 != 0, u16::from(x & 0x7F)));
            }
        }
        out.push((id, list));
    }
    Ok(out)
}

/// Builds a minimal still HEIF for tests and for wrapping coded images.
#[cfg(test)]
pub(crate) mod build {
    use super::*;

    /// `ftyp` with the given brands.
    pub(crate) fn ftyp(major: &[u8; 4], compatible: &[&[u8; 4]]) -> Vec<u8> {
        let mut body = major.to_vec();
        body.extend_from_slice(&[0; 4]);
        for c in compatible {
            body.extend_from_slice(*c);
        }
        make_box(b"ftyp", &body)
    }

    /// A HEIF with one primary coded item of `kind` carrying `properties`.
    pub(crate) fn single(major: &[u8; 4], kind: &[u8; 4], coded: Vec<u8>, properties: Vec<Vec<u8>>) -> Heif {
        let hdlr_box = make_box(b"hdlr", &[&[0u8; 8][..], b"pict", &[0u8; 13]].concat());
        let assoc: Vec<(bool, u16)> = (1..=properties.len() as u16).map(|i| (true, i)).collect();
        Heif {
            ftyp: ftyp(major, &[b"mif1", major]),
            hdlr: hdlr_box,
            primary: 1,
            items: vec![Item {
                id: 1,
                kind: *kind,
                infe_tail: vec![0],
                infe_flags: 0,
                protection_index: 0,
                data: coded,
            }],
            properties,
            associations: vec![(1, assoc)],
            references: Vec::new(),
            other_meta: Vec::new(),
        }
    }

    pub(crate) fn ispe(w: u32, h: u32) -> Vec<u8> {
        let mut b = vec![0, 0, 0, 0];
        b.extend_from_slice(&w.to_be_bytes());
        b.extend_from_slice(&h.to_be_bytes());
        make_box(b"ispe", &b)
    }
}

#[cfg(test)]
mod tests {
    use super::build::*;
    use super::*;

    #[test]
    fn round_trips_and_strips_metadata() {
        let mut heif = single(b"heic", b"hvc1", vec![1, 2, 3, 4, 5], vec![ispe(64, 48)]);
        let exif = crate::meta::tests::sample_exif(1);
        heif.add_metadata(Some(&exif), Some(b"<x:xmpmeta/>"));
        let bytes = heif.write();
        let parsed = Heif::parse(&bytes).unwrap();
        assert_eq!(parsed.items.len(), 3);
        assert_eq!(parsed.item(1).unwrap().data, [1, 2, 3, 4, 5]);
        let (e, x) = parsed.metadata();
        assert_eq!(e, Some(&exif[..]));
        assert_eq!(x, Some(&b"<x:xmpmeta/>"[..]));
        assert_eq!(parsed.property(1, b"ispe").map(|p| p.len()), Some(12));
        assert_eq!(parsed.references_to(1, b"cdsc").len(), 2);

        let mut stripped = parsed.clone();
        assert!(stripped.strip_metadata());
        stripped.set_icc(b"fake icc profile");
        let out = stripped.write();
        assert!(out.len() < bytes.len());
        let again = Heif::parse(&out).unwrap();
        assert_eq!(again.metadata(), (None, None));
        assert!(again.references.is_empty());
        assert_eq!(again.icc(), Some(&b"fake icc profile"[..]));
        assert_eq!(again.item(1).unwrap().data, [1, 2, 3, 4, 5]);
    }

    /// A grid of `columns`×1 tiles of `tile` px over `width`×`height`, tiles `dimg` from item 1.
    fn grid_file(width: u16, height: u16, columns: u8, tile: (u32, u32), dimg: Vec<u32>) -> Heif {
        let mut grid = vec![0, 0, 0, columns - 1];
        grid.extend_from_slice(&width.to_be_bytes());
        grid.extend_from_slice(&height.to_be_bytes());
        let mut heif = single(b"avif", b"grid", grid, vec![ispe(u32::from(width), u32::from(height))]);
        heif.properties.push(ispe(tile.0, tile.1));
        for id in 2..2 + u32::from(columns) {
            heif.items.push(Item {
                id,
                kind: *b"av01",
                infe_tail: vec![0],
                infe_flags: 0,
                protection_index: 0,
                data: vec![id as u8; 4],
            });
            heif.associations.push((id, vec![(true, 2)]));
        }
        heif.references.push(Reference { kind: *b"dimg", from: 1, to: dimg });
        heif
    }

    #[test]
    fn grid_tiles_are_bounded() {
        let ok = Heif::parse(&grid_file(60, 32, 2, (32, 32), vec![2, 3]).write()).unwrap();
        let (g, tiles) = ok.grid_tiles(1, b"av01").unwrap();
        assert_eq!((g.columns, g.rows, g.width, g.height), (2, 1, 60, 32));
        assert_eq!(tiles.iter().map(|t| t.id).collect::<Vec<_>>(), [2, 3]);
        // A grid that names itself as a tile would recurse forever.
        let cyclic = Heif::parse(&grid_file(60, 32, 2, (32, 32), vec![1, 2]).write()).unwrap();
        assert!(matches!(cyclic.grid_tiles(1, b"av01"), Err(CodecError::Unsupported(_))));
        // Tiles far larger than the grid would decode far more than the image.
        let huge = Heif::parse(&grid_file(60, 32, 2, (20_000, 32), vec![2, 3]).write()).unwrap();
        assert!(matches!(huge.grid_tiles(1, b"av01"), Err(CodecError::Corrupt(_))));
        let short = Heif::parse(&grid_file(60, 32, 2, (16, 32), vec![2, 3]).write()).unwrap();
        assert!(matches!(short.grid_tiles(1, b"av01"), Err(CodecError::Corrupt(_))));
        let missing = Heif::parse(&grid_file(60, 32, 2, (32, 32), vec![2]).write()).unwrap();
        assert!(missing.grid_tiles(1, b"av01").is_err());
    }

    #[test]
    fn overlapping_extents_cannot_multiply_memory() {
        let mut heif = single(b"heic", b"hvc1", vec![7; 300_000], vec![ispe(8, 8)]);
        for id in 2..=4 {
            heif.items.push(Item {
                id,
                kind: *b"hvc1",
                infe_tail: vec![0],
                infe_flags: 0,
                protection_index: 0,
                data: vec![id as u8; 300_000],
            });
        }
        let mut bytes = heif.write();
        assert_eq!(Heif::parse(&bytes).unwrap().items.len(), 4);
        // Point every item at the whole file.
        let at = bytes.windows(4).position(|w| w == b"iloc").unwrap() + 4;
        let count = usize::from(u16::from_be_bytes([bytes[at + 6], bytes[at + 7]]));
        let len = bytes.len() as u32;
        for i in 0..count {
            let entry = at + 8 + i * 14;
            bytes[entry + 6..entry + 10].copy_from_slice(&0u32.to_be_bytes());
            bytes[entry + 10..entry + 14].copy_from_slice(&len.to_be_bytes());
        }
        assert!(matches!(Heif::parse(&bytes), Err(CodecError::Corrupt(_))));
    }

    #[test]
    fn rejects_truncated_files() {
        let bytes = single(b"avif", b"av01", vec![9; 32], vec![ispe(1, 1)]).write();
        for cut in [10, 40, bytes.len() - 5] {
            assert!(Heif::parse(&bytes[..cut]).is_err(), "cut at {cut}");
        }
    }
}
