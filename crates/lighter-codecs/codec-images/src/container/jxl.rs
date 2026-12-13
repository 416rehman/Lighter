//! JPEG XL container boxes: metadata removal and codestream extraction.

use lighter_plugin_sdk::CodecError;

const SIGNATURE: &[u8] = &[0, 0, 0, 0x0C, b'J', b'X', b'L', b' ', 0x0D, 0x0A, 0x87, 0x0A];

#[derive(Debug, Clone, Copy)]
struct JxlBox<'a> {
    kind: [u8; 4],
    raw: &'a [u8],
    body: &'a [u8],
}

fn boxes(data: &[u8]) -> Result<Vec<JxlBox<'_>>, CodecError> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at < data.len() {
        let head = data.get(at..at + 8).ok_or_else(|| CodecError::Corrupt("JPEG XL box header is truncated".into()))?;
        let mut size = u64::from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]));
        let kind = [head[4], head[5], head[6], head[7]];
        let mut header = 8usize;
        if size == 1 {
            let l = data
                .get(at + 8..at + 16)
                .ok_or_else(|| CodecError::Corrupt("JPEG XL box header is truncated".into()))?;
            size = u64::from_be_bytes(l.try_into().expect("8 bytes"));
            header = 16;
        } else if size == 0 {
            size = (data.len() - at) as u64;
        }
        let end = usize::try_from(size)
            .ok()
            .and_then(|s| at.checked_add(s))
            .filter(|&e| e <= data.len() && size >= header as u64);
        let Some(end) = end else {
            return Err(CodecError::Corrupt(format!("JPEG XL box {} is truncated", String::from_utf8_lossy(&kind))));
        };
        out.push(JxlBox { kind, raw: &data[at..end], body: &data[at + header..end] });
        at = end;
    }
    Ok(out)
}

/// True for the boxed (ISOBMFF) form of JPEG XL.
pub(crate) fn is_container(data: &[u8]) -> bool {
    data.starts_with(SIGNATURE)
}

/// True when the file carries the data to restore the JPEG it was recompressed from.
pub(crate) fn has_jpeg_reconstruction(data: &[u8]) -> bool {
    is_container(data) && boxes(data).is_ok_and(|all| all.iter().any(|b| &b.kind == b"jbrd"))
}

/// True when the file carries a JUMBF box (in practice, a C2PA manifest), plain or Brotli-wrapped.
pub(crate) fn has_jumbf(data: &[u8]) -> bool {
    is_container(data) && boxes(data).is_ok_and(|all| all.iter().any(|b| &effective_kind(b) == b"jumb"))
}

/// Inner box type of a box, looking through Brotli-compressed `brob` wrappers.
fn effective_kind(b: &JxlBox<'_>) -> [u8; 4] {
    if &b.kind == b"brob" && b.body.len() >= 4 { [b.body[0], b.body[1], b.body[2], b.body[3]] } else { b.kind }
}

/// Exif (TIFF payload) and XMP.
pub(crate) type ExifXmp = (Option<Vec<u8>>, Option<Vec<u8>>);

/// Metadata found in the container when stored uncompressed.
pub(crate) fn metadata(data: &[u8]) -> Result<ExifXmp, CodecError> {
    if !is_container(data) {
        return Ok((None, None));
    }
    let mut exif = None;
    let mut xmp = None;
    for b in boxes(data)? {
        match &b.kind {
            b"Exif" if b.body.len() > 4 && exif.is_none() => {
                let offset = u32::from_be_bytes([b.body[0], b.body[1], b.body[2], b.body[3]]) as usize;
                exif = b.body.get(4 + offset..).map(<[u8]>::to_vec);
            }
            b"xml " if xmp.is_none() => xmp = Some(b.body.to_vec()),
            _ => {}
        }
    }
    Ok((exif, xmp))
}

/// Result of removing metadata from a JPEG XL file.
pub(crate) struct Stripped {
    pub data: Vec<u8>,
    /// JPEG reconstruction data was dropped along with the Exif/XMP it refers to.
    pub dropped_jpeg_reconstruction: bool,
}

/// Removes Exif, XMP and JUMBF boxes (also Brotli-compressed ones). Without anything else to
/// carry, the bare codestream is returned, which saves the container overhead too.
pub(crate) fn strip_metadata(data: &[u8]) -> Result<Stripped, CodecError> {
    if !is_container(data) {
        return Ok(Stripped { data: data.to_vec(), dropped_jpeg_reconstruction: false });
    }
    let all = boxes(data)?;
    let is_meta = |b: &JxlBox<'_>| matches!(&effective_kind(b), b"Exif" | b"xml " | b"jumb");
    let had_meta = all.iter().any(is_meta);
    let has_jbrd = all.iter().any(|b| &b.kind == b"jbrd");
    // Reconstruction data lists the Exif/XMP segments of the original JPEG; it cannot stay
    // when those boxes go.
    let drop_jbrd = had_meta && has_jbrd;
    let kept: Vec<&JxlBox<'_>> = all.iter().filter(|b| !(is_meta(b) || drop_jbrd && &b.kind == b"jbrd")).collect();
    let structural = |b: &&JxlBox<'_>| matches!(&b.kind, b"JXL " | b"ftyp" | b"jxlc" | b"jxlp" | b"jxll");
    let needs_container = kept.iter().any(|b| !structural(b));
    if !needs_container {
        let codestream = codestream(&kept)?;
        return Ok(Stripped { data: codestream, dropped_jpeg_reconstruction: drop_jbrd });
    }
    let mut out = Vec::with_capacity(data.len());
    for b in kept {
        out.extend_from_slice(b.raw);
    }
    Ok(Stripped { data: out, dropped_jpeg_reconstruction: drop_jbrd })
}

/// Concatenated codestream from `jxlc` or the ordered `jxlp` parts.
fn codestream(boxes: &[&JxlBox<'_>]) -> Result<Vec<u8>, CodecError> {
    if let Some(c) = boxes.iter().find(|b| &b.kind == b"jxlc") {
        return Ok(c.body.to_vec());
    }
    let mut parts: Vec<(u32, &[u8])> = boxes
        .iter()
        .filter(|b| &b.kind == b"jxlp" && b.body.len() >= 4)
        .map(|b| (u32::from_be_bytes([b.body[0], b.body[1], b.body[2], b.body[3]]) & 0x7FFF_FFFF, &b.body[4..]))
        .collect();
    if parts.is_empty() {
        return Err(CodecError::Corrupt("JPEG XL container has no codestream".into()));
    }
    parts.sort_by_key(|p| p.0);
    Ok(parts.iter().flat_map(|p| p.1.iter().copied()).collect())
}

/// Wraps a bare codestream in a container carrying Exif and XMP.
pub(crate) fn with_metadata(data: &[u8], exif: Option<&[u8]>, xmp: Option<&[u8]>) -> Result<Vec<u8>, CodecError> {
    if exif.is_none() && xmp.is_none() {
        return Ok(data.to_vec());
    }
    let mut out = SIGNATURE.to_vec();
    let mut ftyp = b"jxl ".to_vec();
    ftyp.extend_from_slice(&[0, 0, 0, 0]);
    ftyp.extend_from_slice(b"jxl ");
    push_box(&mut out, b"ftyp", &ftyp);
    let mut level_and_rest: Vec<JxlBox<'_>> = Vec::new();
    let all;
    if is_container(data) {
        all = boxes(data)?;
        level_and_rest
            .extend(all.iter().filter(|b| !matches!(&b.kind, b"JXL " | b"ftyp" | b"Exif" | b"xml ")).copied());
    }
    if let Some(exif) = exif {
        let mut body = vec![0, 0, 0, 0];
        body.extend_from_slice(exif);
        push_box(&mut out, b"Exif", &body);
    }
    if let Some(xmp) = xmp {
        push_box(&mut out, b"xml ", xmp);
    }
    if level_and_rest.is_empty() {
        push_box(&mut out, b"jxlc", data);
    } else {
        for b in level_and_rest {
            out.extend_from_slice(b.raw);
        }
    }
    Ok(out)
}

fn push_box(out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(&((body.len() + 8) as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_to_bare_codestream() {
        let codestream = [0xFF, 0x0A, 1, 2, 3];
        let exif = crate::meta::tests::sample_exif(1);
        let boxed = with_metadata(&codestream, Some(&exif), Some(b"<x/>")).unwrap();
        assert!(is_container(&boxed));
        let (e, x) = metadata(&boxed).unwrap();
        assert_eq!(e.as_deref(), Some(&exif[..]));
        assert_eq!(x.as_deref(), Some(&b"<x/>"[..]));
        let s = strip_metadata(&boxed).unwrap();
        assert_eq!(s.data, codestream);
        assert!(!s.dropped_jpeg_reconstruction);
    }

    #[test]
    fn keeps_container_for_jpeg_reconstruction_without_metadata() {
        let mut boxed = SIGNATURE.to_vec();
        push_box(&mut boxed, b"ftyp", b"jxl \0\0\0\0jxl ");
        push_box(&mut boxed, b"jbrd", &[1, 2]);
        push_box(&mut boxed, b"jxlc", &[0xFF, 0x0A]);
        let s = strip_metadata(&boxed).unwrap();
        assert_eq!(s.data, boxed);
        push_box(&mut boxed, b"Exif", &[0, 0, 0, 0, b'I', b'I']);
        let s = strip_metadata(&boxed).unwrap();
        assert!(s.dropped_jpeg_reconstruction);
        assert_eq!(s.data, [0xFF, 0x0A]);
        assert!(strip_metadata(&boxed[..boxed.len() - 3]).is_err());
    }
}
