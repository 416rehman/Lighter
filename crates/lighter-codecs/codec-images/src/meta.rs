//! Image metadata shared by every format: ICC profile, EXIF, XMP and IPTC, plus EXIF helpers.
//!
//! Strip mode keeps the ICC profile (colours depend on it) and the orientation (the picture
//! depends on it) and drops everything else. When a format stores orientation only in EXIF and
//! the pixels are not rotated, a minimal EXIF block holding just the Orientation tag is written.

use lighter_plugin_sdk::common::MetadataMode;

/// Metadata carried from a decoded source to an encoder.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Metadata {
    /// ICC profile bytes.
    pub icc: Option<Vec<u8>>,
    /// TIFF-structured EXIF (starts with `II*\0` or `MM\0*`).
    pub exif: Option<Vec<u8>>,
    /// XMP packet (UTF-8 XML).
    pub xmp: Option<Vec<u8>>,
    /// IPTC-IIM / Photoshop resource block, written back only by formats that carry it natively.
    pub iptc: Option<Vec<u8>>,
    /// EXIF orientation 1-8 that the stored pixels need for display.
    pub orientation: u8,
}

impl Metadata {
    pub(crate) fn new() -> Self {
        Self { orientation: 1, ..Self::default() }
    }

    /// Records EXIF and picks up its orientation.
    pub(crate) fn set_exif(&mut self, raw: &[u8]) {
        if let Some(tiff) = exif::tiff_payload(raw) {
            if let Some(o) = exif::orientation(tiff) {
                self.orientation = o;
            }
            self.exif = Some(tiff.to_vec());
        }
    }

    /// Records an ICC profile if its header is plausible.
    pub(crate) fn set_icc(&mut self, icc: Vec<u8>) {
        if icc::is_valid(&icc) {
            self.icc = Some(icc);
        }
    }

    /// EXIF to embed in the output. `baked` is true when the encoder receives pixels already
    /// rotated to display orientation.
    pub(crate) fn exif_for_output(&self, mode: MetadataMode, baked: bool) -> Option<Vec<u8>> {
        let orientation = if baked { 1 } else { self.orientation };
        match (mode, &self.exif) {
            (MetadataMode::Keep, Some(exif)) => {
                Some(if baked { exif::with_orientation(exif, 1) } else { exif.clone() })
            }
            _ if orientation != 1 => Some(exif::minimal(orientation)),
            _ => None,
        }
    }

    pub(crate) fn xmp_for_output(&self, mode: MetadataMode) -> Option<&[u8]> {
        match mode {
            MetadataMode::Keep => self.xmp.as_deref(),
            MetadataMode::Strip => None,
        }
    }

    pub(crate) fn iptc_for_output(&self, mode: MetadataMode) -> Option<&[u8]> {
        match mode {
            MetadataMode::Keep => self.iptc.as_deref(),
            MetadataMode::Strip => None,
        }
    }

    /// The ICC profile if it describes `channels` colour channels (1 gray, 3 RGB).
    pub(crate) fn icc_for(&self, channels: u8) -> Option<&[u8]> {
        let icc = self.icc.as_deref()?;
        let space = icc::color_space(icc)?;
        let fits = match channels {
            1 => space == *b"GRAY",
            _ => space == *b"RGB ",
        };
        fits.then_some(icc)
    }
}

/// XMP packets are UTF-8 XML; this is the namespace URI that identifies them in PNG/JPEG.
pub(crate) const XMP_JPEG_SIGNATURE: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
pub(crate) const XMP_PNG_KEYWORD: &[u8] = b"XML:com.adobe.xmp";

pub(crate) mod icc {
    /// Minimal sanity check of an ICC header: declared size and the `acsp` signature.
    pub(crate) fn is_valid(icc: &[u8]) -> bool {
        if icc.len() < 132 || &icc[36..40] != b"acsp" {
            return false;
        }
        let declared = u32::from_be_bytes([icc[0], icc[1], icc[2], icc[3]]) as usize;
        declared <= icc.len() && declared >= 132
    }

    /// Data colour space signature (`RGB `, `GRAY`, `CMYK`, …).
    pub(crate) fn color_space(icc: &[u8]) -> Option<[u8; 4]> {
        is_valid(icc).then(|| [icc[16], icc[17], icc[18], icc[19]])
    }

    type Mat = [[f64; 3]; 3];

    const D50: [f64; 3] = [0.9642, 1.0, 0.8249];

    fn mul(a: &Mat, b: &Mat) -> Mat {
        let mut m = [[0.0; 3]; 3];
        for (i, row) in m.iter_mut().enumerate() {
            for (j, v) in row.iter_mut().enumerate() {
                *v = (0..3).map(|k| a[i][k] * b[k][j]).sum();
            }
        }
        m
    }

    fn apply(a: &Mat, v: [f64; 3]) -> [f64; 3] {
        [0, 1, 2].map(|i| a[i][0] * v[0] + a[i][1] * v[1] + a[i][2] * v[2])
    }

    fn invert(m: &Mat) -> Mat {
        let det = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1]) - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
            + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
        let c = |r0: usize, c0: usize, r1: usize, c1: usize| m[r0][c0] * m[r1][c1] - m[r0][c1] * m[r1][c0];
        [
            [c(1, 1, 2, 2) / det, -c(0, 1, 2, 2) / det, c(0, 1, 1, 2) / det],
            [-c(1, 0, 2, 2) / det, c(0, 0, 2, 2) / det, -c(0, 0, 1, 2) / det],
            [c(1, 0, 2, 1) / det, -c(0, 0, 2, 1) / det, c(0, 0, 1, 1) / det],
        ]
    }

    fn xyz(x: f64, y: f64) -> [f64; 3] {
        [x / y, 1.0, (1.0 - x - y) / y]
    }

    /// An ICC v4 display profile for H.273 colour primaries and transfer characteristics, so
    /// images that describe their colours with CICP codes (AVIF/HEIC `nclx`) keep them in formats
    /// that only carry ICC. `None` for sRGB (the default everywhere) and for codes without an ICC
    /// equivalent (PQ/HLG HDR, unspecified primaries).
    pub(crate) fn from_cicp(primaries: u16, transfer: u16) -> Option<Vec<u8>> {
        // (red, green, blue, white) chromaticities.
        let (r, g, b, w) = match primaries {
            1 => ((0.64, 0.33), (0.30, 0.60), (0.15, 0.06), (0.3127, 0.3290)),
            5 => ((0.64, 0.33), (0.29, 0.60), (0.15, 0.06), (0.3127, 0.3290)),
            6 | 7 => ((0.630, 0.340), (0.310, 0.595), (0.155, 0.070), (0.3127, 0.3290)),
            9 => ((0.708, 0.292), (0.170, 0.797), (0.131, 0.046), (0.3127, 0.3290)),
            11 => ((0.680, 0.320), (0.265, 0.690), (0.150, 0.060), (0.314, 0.351)),
            12 => ((0.680, 0.320), (0.265, 0.690), (0.150, 0.060), (0.3127, 0.3290)),
            _ => return None,
        };
        // Parametric curve (ICC type, parameters) mapping encoded values to linear light.
        let curve: (u16, Vec<f64>) = match transfer {
            2 | 13 => (3, vec![2.4, 1.0 / 1.055, 0.055 / 1.055, 1.0 / 12.92, 0.04045]),
            1 | 6 | 14 | 15 => (3, vec![1.0 / 0.45, 1.0 / 1.099, 0.099 / 1.099, 1.0 / 4.5, 0.081]),
            4 => (0, vec![2.2]),
            5 => (0, vec![2.8]),
            8 => (0, vec![1.0]),
            _ => return None,
        };
        if primaries == 1 && matches!(transfer, 2 | 13) {
            return None;
        }
        let [rx, gx, bx, wx] = [xyz(r.0, r.1), xyz(g.0, g.1), xyz(b.0, b.1), xyz(w.0, w.1)];
        let p: Mat = [[rx[0], gx[0], bx[0]], [rx[1], gx[1], bx[1]], [rx[2], gx[2], bx[2]]];
        let s = apply(&invert(&p), wx);
        let to_xyz: Mat = [0, 1, 2].map(|i| [p[i][0] * s[0], p[i][1] * s[1], p[i][2] * s[2]]);
        const BRADFORD: Mat = [[0.8951, 0.2664, -0.1614], [-0.7502, 1.7135, 0.0367], [0.0389, -0.0685, 1.0296]];
        let (src, dst) = (apply(&BRADFORD, wx), apply(&BRADFORD, D50));
        let scale: Mat = [[dst[0] / src[0], 0.0, 0.0], [0.0, dst[1] / src[1], 0.0], [0.0, 0.0, dst[2] / src[2]]];
        let chad = mul(&invert(&BRADFORD), &mul(&scale, &BRADFORD));
        let d50 = mul(&chad, &to_xyz);

        let s15 = |v: f64| ((v * 65_536.0).round() as i32).to_be_bytes();
        let xyz_tag = |v: [f64; 3]| {
            let mut t = b"XYZ \0\0\0\0".to_vec();
            for c in v {
                t.extend_from_slice(&s15(c));
            }
            t
        };
        let mluc = |text: &str| {
            let utf16: Vec<u8> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
            let mut t = b"mluc\0\0\0\0".to_vec();
            t.extend_from_slice(&1u32.to_be_bytes());
            t.extend_from_slice(&12u32.to_be_bytes());
            t.extend_from_slice(b"enUS");
            t.extend_from_slice(&(utf16.len() as u32).to_be_bytes());
            t.extend_from_slice(&28u32.to_be_bytes());
            t.extend_from_slice(&utf16);
            t
        };
        let mut para = b"para\0\0\0\0".to_vec();
        para.extend_from_slice(&curve.0.to_be_bytes());
        para.extend_from_slice(&[0, 0]);
        for v in &curve.1 {
            para.extend_from_slice(&s15(*v));
        }
        let mut chad_tag = b"sf32\0\0\0\0".to_vec();
        for row in chad {
            for v in row {
                chad_tag.extend_from_slice(&s15(v));
            }
        }
        let name = match primaries {
            9 => "Rec. 2020",
            11 => "DCI-P3",
            12 => "Display P3",
            1 => "Rec. 709",
            _ => "Rec. 601",
        };
        let tags: Vec<(&[u8; 4], Vec<u8>)> = vec![
            (b"desc", mluc(name)),
            (b"cprt", mluc("No copyright, use freely")),
            (b"wtpt", xyz_tag(D50)),
            (b"chad", chad_tag),
            (b"rXYZ", xyz_tag([d50[0][0], d50[1][0], d50[2][0]])),
            (b"gXYZ", xyz_tag([d50[0][1], d50[1][1], d50[2][1]])),
            (b"bXYZ", xyz_tag([d50[0][2], d50[1][2], d50[2][2]])),
            (b"rTRC", para.clone()),
            (b"gTRC", para.clone()),
            (b"bTRC", para),
        ];
        let table_len = 4 + 12 * tags.len();
        let mut offset = 128 + table_len;
        let mut table = (tags.len() as u32).to_be_bytes().to_vec();
        let mut body = Vec::new();
        for (sig, data) in &tags {
            table.extend_from_slice(*sig);
            table.extend_from_slice(&(offset as u32).to_be_bytes());
            table.extend_from_slice(&(data.len() as u32).to_be_bytes());
            body.extend_from_slice(data);
            let pad = (4 - data.len() % 4) % 4;
            body.extend(std::iter::repeat_n(0u8, pad));
            offset += data.len() + pad;
        }
        let mut header = vec![0u8; 128];
        header[0..4].copy_from_slice(&(offset as u32).to_be_bytes());
        header[8..12].copy_from_slice(&[4, 0x30, 0, 0]);
        header[12..16].copy_from_slice(b"mntr");
        header[16..20].copy_from_slice(b"RGB ");
        header[20..24].copy_from_slice(b"XYZ ");
        // Creation date 2024-01-01 00:00:00.
        header[24..36].copy_from_slice(&[0x07, 0xE8, 0, 1, 0, 1, 0, 0, 0, 0, 0, 0]);
        header[36..40].copy_from_slice(b"acsp");
        for (i, v) in D50.iter().enumerate() {
            header[68 + i * 4..72 + i * 4].copy_from_slice(&s15(*v));
        }
        let mut icc = header;
        icc.extend_from_slice(&table);
        icc.extend_from_slice(&body);
        Some(icc)
    }
}

pub(crate) mod exif {
    const TAG_ORIENTATION: u16 = 0x0112;
    #[cfg(test)]
    const TAG_GPS_IFD: u16 = 0x8825;
    #[cfg(test)]
    const TAG_EXIF_IFD: u16 = 0x8769;
    const TYPE_SHORT: u16 = 3;

    /// The TIFF structure inside an EXIF block, skipping an `Exif\0\0` prefix.
    pub(crate) fn tiff_payload(raw: &[u8]) -> Option<&[u8]> {
        let body = raw.strip_prefix(b"Exif\0\0").unwrap_or(raw);
        let valid = body.len() >= 8 && (body.starts_with(b"II*\0") || body.starts_with(b"MM\0*"));
        valid.then_some(body)
    }

    struct Reader<'a> {
        data: &'a [u8],
        big_endian: bool,
    }

    impl<'a> Reader<'a> {
        fn new(data: &'a [u8]) -> Option<Self> {
            let big_endian = match data.get(..4)? {
                b"II*\0" => false,
                b"MM\0*" => true,
                _ => return None,
            };
            Some(Self { data, big_endian })
        }

        fn u16(&self, at: usize) -> Option<u16> {
            let b: [u8; 2] = self.data.get(at..at.checked_add(2)?)?.try_into().ok()?;
            Some(if self.big_endian { u16::from_be_bytes(b) } else { u16::from_le_bytes(b) })
        }

        fn u32(&self, at: usize) -> Option<u32> {
            let b: [u8; 4] = self.data.get(at..at.checked_add(4)?)?.try_into().ok()?;
            Some(if self.big_endian { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) })
        }

        /// (tag, type, count, offset of the entry) for each IFD0 entry.
        fn ifd0_entries(&self) -> Option<Vec<(u16, u16, u32, usize)>> {
            let ifd = self.u32(4)? as usize;
            let count = self.u16(ifd)? as usize;
            let mut out = Vec::with_capacity(count.min(512));
            for i in 0..count.min(512) {
                let at = ifd + 2 + i * 12;
                out.push((self.u16(at)?, self.u16(at + 2)?, self.u32(at + 4)?, at));
            }
            Some(out)
        }
    }

    /// The Orientation tag (1-8) of IFD0.
    pub(crate) fn orientation(tiff: &[u8]) -> Option<u8> {
        let r = Reader::new(tiff)?;
        let (_, ty, count, at) = r.ifd0_entries()?.into_iter().find(|e| e.0 == TAG_ORIENTATION)?;
        if ty != TYPE_SHORT || count != 1 {
            return None;
        }
        let v = r.u16(at + 8)?;
        (1..=8).contains(&v).then_some(v as u8)
    }

    /// True when IFD0 points at a GPS IFD.
    #[cfg(test)]
    pub(crate) fn has_gps(tiff: &[u8]) -> bool {
        Reader::new(tiff).and_then(|r| r.ifd0_entries()).is_some_and(|e| e.iter().any(|e| e.0 == TAG_GPS_IFD))
    }

    /// True when IFD0 points at an EXIF sub-IFD (camera settings, dates, …).
    #[cfg(test)]
    pub(crate) fn has_exif_ifd(tiff: &[u8]) -> bool {
        Reader::new(tiff).and_then(|r| r.ifd0_entries()).is_some_and(|e| e.iter().any(|e| e.0 == TAG_EXIF_IFD))
    }

    /// True for a block that holds nothing but an orientation, as written by [`minimal`].
    #[cfg(test)]
    pub(crate) fn is_minimal(tiff: &[u8]) -> bool {
        Reader::new(tiff).and_then(|r| r.ifd0_entries()).is_some_and(|e| e.iter().all(|e| e.0 == TAG_ORIENTATION))
    }

    /// A 26-byte big-endian TIFF block with a single IFD0 entry: Orientation.
    pub(crate) fn minimal(orientation: u8) -> Vec<u8> {
        let mut v = Vec::with_capacity(26);
        v.extend_from_slice(b"MM\0*");
        v.extend_from_slice(&8u32.to_be_bytes());
        v.extend_from_slice(&1u16.to_be_bytes());
        v.extend_from_slice(&TAG_ORIENTATION.to_be_bytes());
        v.extend_from_slice(&TYPE_SHORT.to_be_bytes());
        v.extend_from_slice(&1u32.to_be_bytes());
        v.extend_from_slice(&u16::from(orientation.clamp(1, 8)).to_be_bytes());
        v.extend_from_slice(&[0, 0]);
        v.extend_from_slice(&0u32.to_be_bytes());
        v
    }

    /// A copy of `tiff` with the Orientation tag set to `orientation` (no-op when absent).
    pub(crate) fn with_orientation(tiff: &[u8], orientation: u8) -> Vec<u8> {
        let mut out = tiff.to_vec();
        let Some(r) = Reader::new(tiff) else { return out };
        let Some(entries) = r.ifd0_entries() else { return out };
        if let Some(&(_, TYPE_SHORT, 1, at)) = entries.iter().find(|e| e.0 == TAG_ORIENTATION) {
            let v = u16::from(orientation);
            let bytes = if r.big_endian { v.to_be_bytes() } else { v.to_le_bytes() };
            out[at + 8..at + 10].copy_from_slice(&bytes);
        }
        out
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A little-endian EXIF block with Orientation, a GPS IFD (latitude) and an EXIF IFD.
    pub(crate) fn sample_exif(orientation: u16) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(b"II*\0");
        v.extend_from_slice(&8u32.to_le_bytes());
        // IFD0 at 8: 3 entries.
        v.extend_from_slice(&3u16.to_le_bytes());
        let entry = |v: &mut Vec<u8>, tag: u16, ty: u16, count: u32, value: u32| {
            v.extend_from_slice(&tag.to_le_bytes());
            v.extend_from_slice(&ty.to_le_bytes());
            v.extend_from_slice(&count.to_le_bytes());
            v.extend_from_slice(&value.to_le_bytes());
        };
        entry(&mut v, 0x0112, 3, 1, u32::from(orientation));
        entry(&mut v, 0x8769, 4, 1, 50);
        entry(&mut v, 0x8825, 4, 1, 68);
        v.extend_from_slice(&0u32.to_le_bytes());
        // EXIF IFD at 50: one ASCII DateTimeOriginal stored inline-ish (count 4).
        assert_eq!(v.len(), 50);
        v.extend_from_slice(&1u16.to_le_bytes());
        entry(&mut v, 0x9003, 2, 4, u32::from_le_bytes(*b"2026"));
        v.extend_from_slice(&0u32.to_le_bytes());
        // GPS IFD at 68: GPSLatitudeRef 'N'.
        assert_eq!(v.len(), 68);
        v.extend_from_slice(&1u16.to_le_bytes());
        entry(&mut v, 0x0001, 2, 2, u32::from_le_bytes(*b"N\0\0\0"));
        v.extend_from_slice(&0u32.to_le_bytes());
        v
    }

    #[test]
    fn cicp_profiles() {
        assert!(icc::from_cicp(1, 13).is_none());
        assert!(icc::from_cicp(9, 16).is_none(), "PQ has no ICC equivalent");
        let p3 = icc::from_cicp(12, 13).unwrap();
        assert_eq!(icc::color_space(&p3), Some(*b"RGB "));
        // The colorants of a D65 space adapted to D50 sum to the D50 white.
        let tag = |sig: &[u8; 4]| {
            let n = u32::from_be_bytes(p3[128..132].try_into().unwrap()) as usize;
            (0..n).find_map(|i| {
                let e = &p3[132 + i * 12..144 + i * 12];
                (&e[..4] == sig).then(|| u32::from_be_bytes(e[4..8].try_into().unwrap()) as usize)
            })
        };
        let read = |sig: &[u8; 4], k: usize| {
            let at = tag(sig).unwrap() + 8 + k * 4;
            f64::from(i32::from_be_bytes(p3[at..at + 4].try_into().unwrap())) / 65_536.0
        };
        for k in 0..3 {
            let sum = read(b"rXYZ", k) + read(b"gXYZ", k) + read(b"bXYZ", k);
            assert!((sum - [0.9642, 1.0, 0.8249][k]).abs() < 0.002, "component {k}: {sum}");
        }
    }

    #[test]
    fn reads_orientation_and_gps() {
        let e = sample_exif(6);
        assert_eq!(exif::orientation(&e), Some(6));
        assert!(exif::has_gps(&e));
        assert!(exif::has_exif_ifd(&e));
        assert!(!exif::is_minimal(&e));
        let mut prefixed = b"Exif\0\0".to_vec();
        prefixed.extend_from_slice(&e);
        assert_eq!(exif::tiff_payload(&prefixed), Some(&e[..]));
        assert_eq!(exif::orientation(&exif::with_orientation(&e, 1)), Some(1));
        assert!(exif::has_gps(&exif::with_orientation(&e, 1)));
    }

    #[test]
    fn minimal_block_holds_only_orientation() {
        let m = exif::minimal(8);
        assert_eq!(m.len(), 26);
        assert_eq!(exif::orientation(&m), Some(8));
        assert!(!exif::has_gps(&m));
        assert!(exif::is_minimal(&m));
    }

    #[test]
    fn garbage_exif_is_ignored() {
        assert_eq!(exif::orientation(b"MM\0*\xff\xff\xff\xff"), None);
        assert_eq!(exif::orientation(b"II*\0\x08\0\0\0\xff\xff"), None);
        assert!(exif::tiff_payload(b"nope").is_none());
        let mut m = Metadata::new();
        m.set_exif(b"Exif\0\0garbage");
        assert!(m.exif.is_none());
        assert_eq!(m.orientation, 1);
    }

    #[test]
    fn output_policy() {
        let mut m = Metadata::new();
        m.set_exif(&sample_exif(6));
        m.xmp = Some(b"<x:xmpmeta/>".to_vec());
        let strip = m.exif_for_output(MetadataMode::Strip, false).unwrap();
        assert!(exif::is_minimal(&strip) && exif::orientation(&strip) == Some(6));
        assert_eq!(m.exif_for_output(MetadataMode::Strip, true), None);
        let keep = m.exif_for_output(MetadataMode::Keep, true).unwrap();
        assert!(exif::has_gps(&keep) && exif::orientation(&keep) == Some(1));
        assert!(m.xmp_for_output(MetadataMode::Strip).is_none());
        assert!(m.xmp_for_output(MetadataMode::Keep).is_some());
    }
}
