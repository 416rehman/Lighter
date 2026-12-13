//! TIFF structure: reading every page's tags and strip/tile data, rewriting pages losslessly
//! (Deflate + horizontal predictor) and writing the file back in its own byte order.

use lighter_plugin_sdk::CodecError;

pub(crate) const TAG_WIDTH: u16 = 256;
pub(crate) const TAG_HEIGHT: u16 = 257;
pub(crate) const TAG_BITS_PER_SAMPLE: u16 = 258;
pub(crate) const TAG_COMPRESSION: u16 = 259;
pub(crate) const TAG_PHOTOMETRIC: u16 = 262;
pub(crate) const TAG_STRIP_OFFSETS: u16 = 273;
pub(crate) const TAG_ORIENTATION: u16 = 274;
pub(crate) const TAG_SAMPLES_PER_PIXEL: u16 = 277;
pub(crate) const TAG_ROWS_PER_STRIP: u16 = 278;
pub(crate) const TAG_STRIP_BYTE_COUNTS: u16 = 279;
pub(crate) const TAG_PLANAR: u16 = 284;
pub(crate) const TAG_PREDICTOR: u16 = 317;
pub(crate) const TAG_COLOR_MAP: u16 = 320;
pub(crate) const TAG_TILE_WIDTH: u16 = 322;
pub(crate) const TAG_TILE_LENGTH: u16 = 323;
pub(crate) const TAG_TILE_OFFSETS: u16 = 324;
pub(crate) const TAG_TILE_BYTE_COUNTS: u16 = 325;
pub(crate) const TAG_SUB_IFDS: u16 = 330;
pub(crate) const TAG_EXTRA_SAMPLES: u16 = 338;
pub(crate) const TAG_SAMPLE_FORMAT: u16 = 339;
pub(crate) const TAG_JPEG_TABLES: u16 = 347;
pub(crate) const TAG_XMP: u16 = 700;
pub(crate) const TAG_IPTC: u16 = 33723;
pub(crate) const TAG_PHOTOSHOP: u16 = 34377;
pub(crate) const TAG_EXIF_IFD: u16 = 34665;
pub(crate) const TAG_ICC: u16 = 34675;
pub(crate) const TAG_GPS_IFD: u16 = 34853;
pub(crate) const TAG_INTEROP_IFD: u16 = 40965;

/// Tags removed in Strip mode: descriptive text, camera and editor data, Exif/GPS, XMP, IPTC.
const STRIP_TAGS: &[u16] = &[
    269,
    270,
    271,
    272,
    305,
    306,
    315,
    316,
    33432,
    TAG_XMP,
    TAG_IPTC,
    TAG_PHOTOSHOP,
    TAG_EXIF_IFD,
    TAG_GPS_IFD,
    37724,
    42016,
    50341,
    18246,
    18249,
    40091,
    40092,
    40093,
    40094,
    40095,
];

/// Tags that hold the layout of image data and are rebuilt when writing.
const LAYOUT_TAGS: &[u16] = &[
    TAG_STRIP_OFFSETS,
    TAG_STRIP_BYTE_COUNTS,
    TAG_TILE_OFFSETS,
    TAG_TILE_BYTE_COUNTS,
    TAG_ROWS_PER_STRIP,
    TAG_TILE_WIDTH,
    TAG_TILE_LENGTH,
    TAG_COMPRESSION,
    TAG_PREDICTOR,
    TAG_JPEG_TABLES,
];

/// Pointer tags whose value is a sub-IFD carried as a nested directory.
const POINTER_TAGS: &[u16] = &[TAG_EXIF_IFD, TAG_GPS_IFD, TAG_INTEROP_IFD];

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Entry {
    pub tag: u16,
    pub ty: u16,
    pub count: u64,
    /// Value bytes in the file's byte order.
    pub value: Vec<u8>,
    /// Nested directory of a pointer tag.
    pub sub: Option<Box<Ifd>>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Ifd {
    pub entries: Vec<Entry>,
}

/// How a page's image data is laid out.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Page {
    /// Tags except the layout tags, which are kept separately.
    pub ifd: Ifd,
    pub layout: Vec<Entry>,
    /// Compressed strips or tiles, in order.
    pub chunks: Vec<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub(crate) struct Tiff {
    pub big_endian: bool,
    pub bigtiff: bool,
    pub pages: Vec<Page>,
}

fn type_size(ty: u16) -> Option<usize> {
    Some(match ty {
        1 | 2 | 6 | 7 => 1,
        3 | 8 => 2,
        4 | 9 | 11 | 13 => 4,
        5 | 10 | 12 | 16 | 17 | 18 => 8,
        _ => return None,
    })
}

fn corrupt(what: impl Into<String>) -> CodecError {
    CodecError::Corrupt(format!("TIFF: {}", what.into()))
}

struct Rd<'a> {
    data: &'a [u8],
    big: bool,
}

impl Rd<'_> {
    fn bytes(&self, at: u64, n: usize) -> Result<&[u8], CodecError> {
        let at = usize::try_from(at).map_err(|_| corrupt("offset out of range"))?;
        self.data
            .get(at..at.checked_add(n).ok_or_else(|| corrupt("offset overflows"))?)
            .ok_or_else(|| corrupt("offset outside the file"))
    }

    fn u16(&self, at: u64) -> Result<u16, CodecError> {
        let b = self.bytes(at, 2)?;
        Ok(if self.big { u16::from_be_bytes([b[0], b[1]]) } else { u16::from_le_bytes([b[0], b[1]]) })
    }

    fn u32(&self, at: u64) -> Result<u32, CodecError> {
        let b: [u8; 4] = self.bytes(at, 4)?.try_into().expect("4 bytes");
        Ok(if self.big { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) })
    }

    fn u64(&self, at: u64) -> Result<u64, CodecError> {
        let b: [u8; 8] = self.bytes(at, 8)?.try_into().expect("8 bytes");
        Ok(if self.big { u64::from_be_bytes(b) } else { u64::from_le_bytes(b) })
    }
}

impl Entry {
    /// Unsigned integer values (BYTE, SHORT, LONG, LONG8, IFD).
    pub(crate) fn uints(&self, big: bool) -> Vec<u64> {
        let Some(size) = type_size(self.ty) else { return Vec::new() };
        if !matches!(self.ty, 1 | 3 | 4 | 13 | 16 | 18) {
            return Vec::new();
        }
        self.value
            .chunks_exact(size)
            .map(|c| match size {
                1 => u64::from(c[0]),
                2 => u64::from(if big { u16::from_be_bytes([c[0], c[1]]) } else { u16::from_le_bytes([c[0], c[1]]) }),
                4 => {
                    let a = [c[0], c[1], c[2], c[3]];
                    u64::from(if big { u32::from_be_bytes(a) } else { u32::from_le_bytes(a) })
                }
                _ => {
                    let a: [u8; 8] = c.try_into().expect("8 bytes");
                    if big { u64::from_be_bytes(a) } else { u64::from_le_bytes(a) }
                }
            })
            .collect()
    }

    pub(crate) fn short(tag: u16, values: &[u16], big: bool) -> Self {
        let value = values.iter().flat_map(|v| if big { v.to_be_bytes() } else { v.to_le_bytes() }).collect();
        Self { tag, ty: 3, count: values.len() as u64, value, sub: None }
    }

    pub(crate) fn long(tag: u16, values: &[u32], big: bool) -> Self {
        let value = values.iter().flat_map(|v| if big { v.to_be_bytes() } else { v.to_le_bytes() }).collect();
        Self { tag, ty: 4, count: values.len() as u64, value, sub: None }
    }

    pub(crate) fn undefined(tag: u16, bytes: &[u8]) -> Self {
        Self { tag, ty: 7, count: bytes.len() as u64, value: bytes.to_vec(), sub: None }
    }
}

impl Ifd {
    pub(crate) fn get(&self, tag: u16) -> Option<&Entry> {
        self.entries.iter().find(|e| e.tag == tag)
    }

    pub(crate) fn uint(&self, tag: u16, big: bool) -> Option<u64> {
        self.get(tag).and_then(|e| e.uints(big).first().copied())
    }

    pub(crate) fn set(&mut self, entry: Entry) {
        match self.entries.iter_mut().find(|e| e.tag == entry.tag) {
            Some(e) => *e = entry,
            None => {
                self.entries.push(entry);
                self.entries.sort_by_key(|e| e.tag);
            }
        }
    }
}

impl Tiff {
    pub(crate) fn parse(data: &[u8]) -> Result<Self, CodecError> {
        let (big, bigtiff) = match data.get(..4) {
            Some(b"II*\0") => (false, false),
            Some(b"MM\0*") => (true, false),
            Some(b"II+\0") => (false, true),
            Some(b"MM\0+") => (true, true),
            _ => return Err(corrupt("bad header")),
        };
        let rd = Rd { data, big };
        let mut next = if bigtiff { rd.u64(8)? } else { u64::from(rd.u32(4)?) };
        let mut pages = Vec::new();
        let mut seen = Vec::new();
        while next != 0 {
            if seen.contains(&next) || pages.len() >= 4096 {
                return Err(corrupt("IFD chain loops"));
            }
            seen.push(next);
            let (ifd, following) = read_ifd(&rd, next, bigtiff, 0)?;
            if ifd.get(TAG_SUB_IFDS).is_some() {
                return Err(CodecError::Unsupported(
                    "TIFF files with sub-images (SubIFDs, as in camera raw) are not supported".into(),
                ));
            }
            pages.push(split_page(ifd, &rd)?);
            next = following;
        }
        if pages.is_empty() {
            return Err(corrupt("no images"));
        }
        Ok(Self { big_endian: big, bigtiff, pages })
    }

    pub(crate) fn write(&self) -> Result<Vec<u8>, CodecError> {
        let mut w = Writer { out: Vec::new(), big: self.big_endian, bigtiff: self.bigtiff, last_next_link: 0 };
        if self.bigtiff {
            w.out.extend_from_slice(if self.big_endian { b"MM\0+" } else { b"II+\0" });
            w.put_u16(8);
            w.put_u16(0);
            w.put_u64(0);
        } else {
            w.out.extend_from_slice(if self.big_endian { b"MM\0*" } else { b"II*\0" });
            w.put_u32(0);
        }
        let mut link_at = if self.bigtiff { 8 } else { 4 };
        for page in &self.pages {
            w.align();
            let mut offsets = Vec::with_capacity(page.chunks.len());
            for chunk in &page.chunks {
                offsets.push(w.out.len() as u64);
                w.out.extend_from_slice(chunk);
                w.align();
            }
            let mut ifd = page.ifd.clone();
            for e in &page.layout {
                ifd.set(e.clone());
            }
            let tiled = page.layout.iter().any(|e| e.tag == TAG_TILE_WIDTH);
            let (off_tag, count_tag) = if tiled {
                (TAG_TILE_OFFSETS, TAG_TILE_BYTE_COUNTS)
            } else {
                (TAG_STRIP_OFFSETS, TAG_STRIP_BYTE_COUNTS)
            };
            let counts: Vec<u64> = page.chunks.iter().map(|c| c.len() as u64).collect();
            ifd.set(w.offsets_entry(off_tag, &offsets)?);
            ifd.set(w.offsets_entry(count_tag, &counts)?);
            let at = w.write_ifd(&ifd)?;
            w.patch_offset(link_at, at)?;
            link_at = w.last_next_link;
        }
        Ok(w.out)
    }
}

fn read_ifd(rd: &Rd<'_>, at: u64, bigtiff: bool, depth: u8) -> Result<(Ifd, u64), CodecError> {
    if depth > 4 {
        return Err(corrupt("sub-IFDs nest too deeply"));
    }
    let (count, entry_size, start) =
        if bigtiff { (rd.u64(at)?, 20u64, at + 8) } else { (u64::from(rd.u16(at)?), 12u64, at + 2) };
    if count > 4096 {
        return Err(corrupt("IFD has too many entries"));
    }
    let mut entries = Vec::with_capacity(count as usize);
    for i in 0..count {
        let e = start + i * entry_size;
        let tag = rd.u16(e)?;
        let ty = rd.u16(e + 2)?;
        let n = if bigtiff { rd.u64(e + 4)? } else { u64::from(rd.u32(e + 4)?) };
        let Some(size) = type_size(ty) else { continue };
        let len = n.checked_mul(size as u64).filter(|&l| l <= 1 << 30).ok_or_else(|| corrupt("tag value too large"))?
            as usize;
        let inline = if bigtiff { 8 } else { 4 };
        let value_at = if len <= inline {
            e + if bigtiff { 12 } else { 8 }
        } else if bigtiff {
            rd.u64(e + 12)?
        } else {
            u64::from(rd.u32(e + 8)?)
        };
        let value = rd.bytes(value_at, len)?.to_vec();
        let mut entry = Entry { tag, ty, count: n, value, sub: None };
        if POINTER_TAGS.contains(&tag)
            && let Some(&offset) = entry.uints(rd.big).first()
        {
            entry.sub = Some(Box::new(read_ifd(rd, offset, bigtiff, depth + 1)?.0));
        }
        entries.push(entry);
    }
    let next_at = start + count * entry_size;
    let next = if bigtiff { rd.u64(next_at)? } else { u64::from(rd.u32(next_at)?) };
    entries.sort_by_key(|e| e.tag);
    Ok((Ifd { entries }, next))
}

fn split_page(mut ifd: Ifd, rd: &Rd<'_>) -> Result<Page, CodecError> {
    let big = rd.big;
    let tiled = ifd.get(TAG_TILE_OFFSETS).is_some();
    let (off_tag, count_tag) =
        if tiled { (TAG_TILE_OFFSETS, TAG_TILE_BYTE_COUNTS) } else { (TAG_STRIP_OFFSETS, TAG_STRIP_BYTE_COUNTS) };
    let offsets = ifd.get(off_tag).map(|e| e.uints(big)).ok_or_else(|| corrupt("page has no image data offsets"))?;
    let counts = ifd.get(count_tag).map(|e| e.uints(big)).ok_or_else(|| corrupt("page has no image data sizes"))?;
    if offsets.len() != counts.len() {
        return Err(corrupt("strip offsets and sizes disagree"));
    }
    let mut chunks = Vec::with_capacity(offsets.len());
    for (&o, &n) in offsets.iter().zip(&counts) {
        let n = usize::try_from(n).map_err(|_| corrupt("strip too large"))?;
        chunks.push(rd.bytes(o, n)?.to_vec());
    }
    let layout: Vec<Entry> = ifd
        .entries
        .iter()
        .filter(|e| LAYOUT_TAGS.contains(&e.tag) && e.tag != off_tag && e.tag != count_tag)
        .cloned()
        .collect();
    ifd.entries.retain(|e| !LAYOUT_TAGS.contains(&e.tag));
    Ok(Page { ifd, layout, chunks })
}

struct Writer {
    out: Vec<u8>,
    big: bool,
    bigtiff: bool,
    last_next_link: usize,
}

impl Writer {
    fn put_u16(&mut self, v: u16) {
        self.out.extend_from_slice(&if self.big { v.to_be_bytes() } else { v.to_le_bytes() });
    }

    fn put_u32(&mut self, v: u32) {
        self.out.extend_from_slice(&if self.big { v.to_be_bytes() } else { v.to_le_bytes() });
    }

    fn put_u64(&mut self, v: u64) {
        self.out.extend_from_slice(&if self.big { v.to_be_bytes() } else { v.to_le_bytes() });
    }

    fn align(&mut self) {
        if self.out.len() % 2 == 1 {
            self.out.push(0);
        }
    }

    fn offset_bytes(&self, v: u64) -> Result<Vec<u8>, CodecError> {
        if self.bigtiff {
            Ok(if self.big { v.to_be_bytes() } else { v.to_le_bytes() }.to_vec())
        } else {
            let v = u32::try_from(v).map_err(|_| CodecError::LimitExceeded("TIFF output exceeds 4 GB".into()))?;
            Ok(if self.big { v.to_be_bytes() } else { v.to_le_bytes() }.to_vec())
        }
    }

    fn offsets_entry(&self, tag: u16, values: &[u64]) -> Result<Entry, CodecError> {
        let mut value = Vec::with_capacity(values.len() * 8);
        for &v in values {
            value.extend_from_slice(&self.offset_bytes(v)?);
        }
        Ok(Entry { tag, ty: if self.bigtiff { 16 } else { 4 }, count: values.len() as u64, value, sub: None })
    }

    fn patch_offset(&mut self, at: usize, value: u64) -> Result<(), CodecError> {
        let bytes = self.offset_bytes(value)?;
        self.out[at..at + bytes.len()].copy_from_slice(&bytes);
        Ok(())
    }

    /// Writes an IFD (and its out-of-line values and sub-IFDs); returns its offset.
    fn write_ifd(&mut self, ifd: &Ifd) -> Result<u64, CodecError> {
        // Sub-IFDs first so their offsets are known.
        let mut sub_offsets = Vec::new();
        for e in &ifd.entries {
            if let Some(sub) = &e.sub {
                let at = self.write_ifd(sub)?;
                sub_offsets.push((e.tag, at));
            }
        }
        self.align();
        let inline = if self.bigtiff { 8 } else { 4 };
        let entry_size = if self.bigtiff { 20 } else { 12 };
        let header = if self.bigtiff { 8 } else { 2 };
        let ifd_at = self.out.len();
        let ifd_len = header + ifd.entries.len() * entry_size + inline;
        let mut values_at = (ifd_at + ifd_len) as u64;
        let mut values: Vec<u8> = Vec::new();
        let mut table: Vec<u8> = Vec::with_capacity(ifd_len);
        let mut w = |b: &[u8]| table.extend_from_slice(b);
        if self.bigtiff {
            w(&self.u64_bytes(ifd.entries.len() as u64));
        } else {
            w(&self.u16_bytes(ifd.entries.len() as u16));
        }
        for e in &ifd.entries {
            let (ty, count, value) = match sub_offsets.iter().find(|s| s.0 == e.tag) {
                Some(&(_, at)) => {
                    let v = self.offset_bytes(at)?;
                    (if self.bigtiff { 18 } else { 13 }, 1u64, v)
                }
                None => (e.ty, e.count, e.value.clone()),
            };
            w(&self.u16_bytes(e.tag));
            w(&self.u16_bytes(ty));
            if self.bigtiff {
                w(&self.u64_bytes(count));
            } else {
                let c = u32::try_from(count).map_err(|_| corrupt("tag count too large"))?;
                w(&self.u32_bytes(c));
            }
            if value.len() <= inline {
                let mut v = value;
                v.resize(inline, 0);
                w(&v);
            } else {
                w(&self.offset_bytes(values_at)?);
                values.extend_from_slice(&value);
                if value.len() % 2 == 1 {
                    values.push(0);
                }
                values_at = (ifd_at + ifd_len + values.len()) as u64;
            }
        }
        let next_link = ifd_at + table.len();
        table.extend(std::iter::repeat_n(0u8, inline));
        self.out.extend_from_slice(&table);
        self.out.extend_from_slice(&values);
        self.last_next_link = next_link;
        Ok(ifd_at as u64)
    }

    fn u16_bytes(&self, v: u16) -> [u8; 2] {
        if self.big { v.to_be_bytes() } else { v.to_le_bytes() }
    }

    fn u32_bytes(&self, v: u32) -> [u8; 4] {
        if self.big { v.to_be_bytes() } else { v.to_le_bytes() }
    }

    fn u64_bytes(&self, v: u64) -> [u8; 8] {
        if self.big { v.to_be_bytes() } else { v.to_le_bytes() }
    }
}

/// Removes metadata tags (Strip mode) from every page.
pub(crate) fn strip_metadata(tiff: &mut Tiff) -> bool {
    let mut changed = false;
    for page in &mut tiff.pages {
        let before = page.ifd.entries.len();
        page.ifd.entries.retain(|e| !STRIP_TAGS.contains(&e.tag));
        changed |= page.ifd.entries.len() != before;
    }
    changed
}

/// Lossless compression codes whose pixels can be re-coded without loss.
pub(crate) fn is_lossless_compression(code: u64) -> bool {
    matches!(code, 1 | 5 | 8 | 32946 | 32773)
}

/// Sample layout of a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Layout {
    pub width: u32,
    pub height: u32,
    pub samples: u16,
    pub bits: u16,
    /// 1 unsigned, 2 signed, 3 float.
    pub sample_format: u16,
}

impl Layout {
    pub(crate) fn of(page: &Page, big: bool) -> Option<Self> {
        let width = u32::try_from(page.ifd.uint(TAG_WIDTH, big)?).ok()?;
        let height = u32::try_from(page.ifd.uint(TAG_HEIGHT, big)?).ok()?;
        let samples = page.ifd.uint(TAG_SAMPLES_PER_PIXEL, big).unwrap_or(1) as u16;
        let bits_all = page.ifd.get(TAG_BITS_PER_SAMPLE).map(|e| e.uints(big)).unwrap_or_else(|| vec![1]);
        let bits = *bits_all.first()? as u16;
        if bits_all.iter().any(|&b| b != u64::from(bits)) {
            return None;
        }
        let sample_format = page.ifd.uint(TAG_SAMPLE_FORMAT, big).unwrap_or(1) as u16;
        Some(Self { width, height, samples, bits, sample_format })
    }

    pub(crate) fn row_bytes(&self) -> usize {
        (self.width as usize * usize::from(self.samples) * usize::from(self.bits)).div_ceil(8)
    }
}

/// Produces a zlib stream.
pub(crate) type Deflate<'a> = dyn Fn(&[u8]) -> Result<Vec<u8>, CodecError> + 'a;

/// Re-codes a page from decoded samples (rows packed, native byte order for >8-bit samples)
/// as Deflate strips with the horizontal predictor where it applies. `deflate` produces a
/// zlib stream.
pub(crate) fn recode_page(
    page: &Page,
    layout: Layout,
    samples: &[u8],
    big: bool,
    deflate: &Deflate<'_>,
) -> Result<Page, CodecError> {
    let row = layout.row_bytes();
    if samples.len() != row * layout.height as usize {
        return Err(corrupt("decoded page size does not match its header"));
    }
    let bytes_per_sample = usize::from(layout.bits / 8);
    let predict = layout.sample_format != 3 && matches!(layout.bits, 8 | 16 | 32);
    const TARGET_STRIP: usize = 512 * 1024;
    let rows_per_strip = (TARGET_STRIP / row.max(1)).clamp(1, layout.height.max(1) as usize);
    let mut chunks = Vec::with_capacity((layout.height as usize).div_ceil(rows_per_strip));
    let mut buf = Vec::with_capacity(rows_per_strip * row);
    for strip in samples.chunks(rows_per_strip * row) {
        buf.clear();
        buf.extend_from_slice(strip);
        if predict {
            for r in buf.chunks_exact_mut(row) {
                predict_row(r, usize::from(layout.samples), bytes_per_sample);
            }
        }
        if big && bytes_per_sample > 1 {
            for s in buf.chunks_exact_mut(bytes_per_sample) {
                s.reverse();
            }
        }
        chunks.push(deflate(&buf)?);
    }
    let mut layout_tags =
        vec![Entry::short(TAG_COMPRESSION, &[8], big), Entry::long(TAG_ROWS_PER_STRIP, &[rows_per_strip as u32], big)];
    if predict {
        layout_tags.push(Entry::short(TAG_PREDICTOR, &[2], big));
    }
    let mut ifd = page.ifd.clone();
    ifd.set(Entry::short(TAG_PLANAR, &[1], big));
    Ok(Page { ifd, layout: layout_tags, chunks })
}

/// Horizontal differencing on native-endian samples.
fn predict_row(row: &mut [u8], samples: usize, bytes: usize) {
    let stride = samples * bytes;
    match bytes {
        1 => {
            for i in (stride..row.len()).rev() {
                row[i] = row[i].wrapping_sub(row[i - stride]);
            }
        }
        2 => {
            let n = row.len() / 2;
            for i in (samples..n).rev() {
                let cur = u16::from_ne_bytes([row[2 * i], row[2 * i + 1]]);
                let prev = u16::from_ne_bytes([row[2 * (i - samples)], row[2 * (i - samples) + 1]]);
                row[2 * i..2 * i + 2].copy_from_slice(&cur.wrapping_sub(prev).to_ne_bytes());
            }
        }
        _ => {
            let n = row.len() / 4;
            for i in (samples..n).rev() {
                let rd = |r: &[u8], j: usize| u32::from_ne_bytes([r[4 * j], r[4 * j + 1], r[4 * j + 2], r[4 * j + 3]]);
                let v = rd(row, i).wrapping_sub(rd(row, i - samples));
                row[4 * i..4 * i + 4].copy_from_slice(&v.to_ne_bytes());
            }
        }
    }
}

/// A standalone EXIF block (TIFF structure) built from a page's descriptive tags and Exif/GPS
/// sub-IFDs, for formats that carry EXIF as a blob.
pub(crate) fn exif_block(page: &Page, big: bool, orientation: u16) -> Option<Vec<u8>> {
    const DESCRIPTIVE: &[u16] = &[270, 271, 272, 305, 306, 315, 316, 33432, TAG_EXIF_IFD, TAG_GPS_IFD];
    let mut ifd = Ifd { entries: page.ifd.entries.iter().filter(|e| DESCRIPTIVE.contains(&e.tag)).cloned().collect() };
    if ifd.entries.is_empty() {
        return None;
    }
    ifd.set(Entry::short(TAG_ORIENTATION, &[orientation], big));
    let mut w = Writer { out: Vec::new(), big, bigtiff: false, last_next_link: 0 };
    w.out.extend_from_slice(if big { b"MM\0*" } else { b"II*\0" });
    w.put_u32(0);
    let at = w.write_ifd(&ifd).ok()?;
    w.patch_offset(4, at).ok()?;
    Some(w.out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An uncompressed RGB8 TIFF with the given extra tags.
    pub(crate) fn rgb_tiff(w: u32, h: u32, big: bool, pixels: &[u8], extra: Vec<Entry>) -> Vec<u8> {
        let mut ifd = Ifd::default();
        ifd.set(Entry::long(TAG_WIDTH, &[w], big));
        ifd.set(Entry::long(TAG_HEIGHT, &[h], big));
        ifd.set(Entry::short(TAG_BITS_PER_SAMPLE, &[8, 8, 8], big));
        ifd.set(Entry::short(TAG_PHOTOMETRIC, &[2], big));
        ifd.set(Entry::short(TAG_SAMPLES_PER_PIXEL, &[3], big));
        ifd.set(Entry::short(TAG_PLANAR, &[1], big));
        for e in extra {
            ifd.set(e);
        }
        let page = Page {
            ifd,
            layout: vec![Entry::short(TAG_COMPRESSION, &[1], big), Entry::long(TAG_ROWS_PER_STRIP, &[h], big)],
            chunks: vec![pixels.to_vec()],
        };
        Tiff { big_endian: big, bigtiff: false, pages: vec![page] }.write().unwrap()
    }

    #[test]
    fn round_trips_both_byte_orders() {
        for big in [false, true] {
            let pixels: Vec<u8> = (0..4 * 3 * 3).map(|i| i as u8).collect();
            let exif_sub = Ifd { entries: vec![Entry::undefined(0x9000, b"0230")] };
            let exif = Entry { sub: Some(Box::new(exif_sub)), ..Entry::long(TAG_EXIF_IFD, &[0], big) };
            let data = rgb_tiff(
                4,
                3,
                big,
                &pixels,
                vec![exif, Entry::undefined(TAG_XMP, b"<x:xmpmeta/>"), Entry::short(TAG_ORIENTATION, &[6], big)],
            );
            let t = Tiff::parse(&data).unwrap();
            assert_eq!(t.big_endian, big);
            let page = &t.pages[0];
            assert_eq!(page.chunks, vec![pixels.clone()]);
            assert_eq!(page.ifd.uint(TAG_ORIENTATION, big), Some(6));
            assert_eq!(page.ifd.get(TAG_EXIF_IFD).unwrap().sub.as_ref().unwrap().entries[0].value, b"0230");
            let exif = exif_block(page, big, 1).unwrap();
            assert_eq!(crate::meta::exif::orientation(&exif), Some(1));
            assert!(crate::meta::exif::has_exif_ifd(&exif));

            let mut stripped = t.clone();
            assert!(strip_metadata(&mut stripped));
            let again = Tiff::parse(&stripped.write().unwrap()).unwrap();
            assert!(again.pages[0].ifd.get(TAG_XMP).is_none() && again.pages[0].ifd.get(TAG_EXIF_IFD).is_none());
            assert_eq!(again.pages[0].ifd.uint(TAG_ORIENTATION, big), Some(6));
        }
    }

    #[test]
    fn predictor_is_reversible() {
        let mut row: Vec<u8> = vec![10, 20, 30, 15, 25, 35, 200, 2, 3];
        let orig = row.clone();
        predict_row(&mut row, 3, 1);
        assert_eq!(&row[..3], &orig[..3]);
        for i in 3..row.len() {
            row[i] = row[i].wrapping_add(row[i - 3]);
        }
        assert_eq!(row, orig);
    }

    #[test]
    fn rejects_broken_files() {
        let data = rgb_tiff(2, 2, false, &[0; 12], Vec::new());
        assert!(Tiff::parse(&data[..data.len() - 4]).is_err());
        assert!(Tiff::parse(b"II*\0\xff\xff\x00\x00").is_err());
        let mut looped = data.clone();
        // Point IFD0's next link at itself.
        let ifd0 = u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as usize;
        let count = u16::from_le_bytes([data[ifd0], data[ifd0 + 1]]) as usize;
        let link = ifd0 + 2 + count * 12;
        looped[link..link + 4].copy_from_slice(&(ifd0 as u32).to_le_bytes());
        assert!(Tiff::parse(&looped).is_err());
    }
}
