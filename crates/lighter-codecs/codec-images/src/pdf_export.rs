//! Single-image PDF writer (`FlateDecode` RGB/Gray + optional `/SMask`, or `/DCTDecode` for JPEG).

use std::io::Write;

use flate2::Compression;
use flate2::write::ZlibEncoder;
use image::RgbaImage;
use lighter_plugin_sdk::CodecError;

const MAX_PDF_POINTS: f64 = 14_400.0;

/// Encodes an RGBA image into a valid single-page PDF 1.4 document.
pub(crate) fn encode_rgba(img: &RgbaImage) -> Result<Vec<u8>, CodecError> {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return Err(CodecError::Corrupt("image has zero dimensions".into()));
    }
    let has_alpha = img.pixels().any(|p| p[3] != 255);
    let gray = img.pixels().all(|p| p[0] == p[1] && p[1] == p[2]);

    let pixels = (w as usize).saturating_mul(h as usize);
    let mut color = Vec::with_capacity(if gray { pixels } else { pixels.saturating_mul(3) });
    let mut alpha = if has_alpha { Vec::with_capacity(pixels) } else { Vec::new() };
    for px in img.pixels() {
        color.push(px[0]);
        if !gray {
            color.push(px[1]);
            color.push(px[2]);
        }
        if has_alpha {
            alpha.push(px[3]);
        }
    }

    let compressed_color = zlib_compress(&color)?;
    let compressed_alpha = if has_alpha { Some(zlib_compress(&alpha)?) } else { None };
    let cs = if gray { "DeviceGray" } else { "DeviceRGB" };
    Ok(assemble_pdf(w, h, cs, "FlateDecode", &compressed_color, compressed_alpha.as_deref()))
}

/// Wraps an already-encoded baseline JPEG stream directly as a single-page `/DCTDecode` PDF.
#[cfg_attr(not(feature = "engine-native"), allow(dead_code))]
pub(crate) fn encode_jpeg_bytes(jpeg: &[u8], width: u32, height: u32, gray: bool) -> Vec<u8> {
    let cs = if gray { "DeviceGray" } else { "DeviceRGB" };
    assemble_pdf(width.max(1), height.max(1), cs, "DCTDecode", jpeg, None)
}

fn zlib_compress(raw: &[u8]) -> Result<Vec<u8>, CodecError> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(raw).and_then(|()| enc.finish()).map_err(|e| CodecError::Other(format!("PDF deflate: {e}")))
}

fn page_points(width: u32, height: u32) -> (f64, f64) {
    let max_side = width.max(height).max(1) as f64;
    let scale = (MAX_PDF_POINTS / max_side).min(1.0);
    let round2 = |v: f64| ((v * 100.0).round() / 100.0).max(1.0);
    (round2(f64::from(width) * scale), round2(f64::from(height) * scale))
}

fn assemble_pdf(
    width: u32,
    height: u32,
    color_space: &str,
    filter: &str,
    stream: &[u8],
    smask: Option<&[u8]>,
) -> Vec<u8> {
    let (pw, ph) = page_points(width, height);
    let mut out = Vec::with_capacity(stream.len() + smask.map_or(0, <[u8]>::len) + 1024);
    out.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");

    let mut offsets: Vec<usize> = Vec::with_capacity(if smask.is_some() { 6 } else { 5 });
    let mut push_obj = |out: &mut Vec<u8>, id: usize, body: &[u8]| {
        offsets.push(out.len());
        out.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    };

    push_obj(&mut out, 1, b"<< /Type /Catalog /Pages 2 0 R >>");
    push_obj(&mut out, 2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>");

    let page = format!(
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {pw} {ph}] /Resources << /XObject << /Im0 5 0 R >> >> /Contents 4 0 R >>"
    );
    push_obj(&mut out, 3, page.as_bytes());

    let content = format!("q\n{pw} 0 0 {ph} 0 0 cm\n/Im0 Do\nQ\n");
    let obj4 = format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len());
    push_obj(&mut out, 4, obj4.as_bytes());

    let smask_entry = if smask.is_some() { " /SMask 6 0 R" } else { "" };
    let img_head = format!(
        "<< /Type /XObject /Subtype /Image /Width {width} /Height {height} /ColorSpace /{color_space} /BitsPerComponent 8 /Filter /{filter}{smask_entry} /Length {} >>\nstream\n",
        stream.len()
    );
    offsets.push(out.len());
    out.extend_from_slice(b"5 0 obj\n");
    out.extend_from_slice(img_head.as_bytes());
    out.extend_from_slice(stream);
    out.extend_from_slice(b"\nendstream\nendobj\n");

    if let Some(alpha) = smask {
        let mask_head = format!(
            "<< /Type /XObject /Subtype /Image /Width {width} /Height {height} /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>\nstream\n",
            alpha.len()
        );
        offsets.push(out.len());
        out.extend_from_slice(b"6 0 obj\n");
        out.extend_from_slice(mask_head.as_bytes());
        out.extend_from_slice(alpha);
        out.extend_from_slice(b"\nendstream\nendobj\n");
    }

    let xref_offset = out.len();
    let count = offsets.len() + 1;
    out.extend_from_slice(format!("xref\n0 {count}\n0000000000 65535 f \n").as_bytes());
    for off in offsets {
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!("trailer\n<< /Size {count} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n").as_bytes(),
    );
    out
}

#[cfg(test)]
mod tests {
    use image::Rgba;

    use super::*;

    #[test]
    fn encodes_opaque_and_transparent_images_to_valid_pdf_structure() {
        let opaque = RgbaImage::from_pixel(40, 20, Rgba([120, 80, 40, 255]));
        let pdf_opaque = encode_rgba(&opaque).unwrap();
        let text = String::from_utf8_lossy(&pdf_opaque);
        assert!(pdf_opaque.starts_with(b"%PDF-1.4\n"));
        assert!(text.contains("/MediaBox [0 0 40 20]"));
        assert!(text.contains("/ColorSpace /DeviceRGB"));
        assert!(!text.contains("/SMask"));
        assert!(text.contains("startxref\n"));
        assert!(text.ends_with("%%EOF\n"));

        let mut alpha = RgbaImage::from_pixel(16, 16, Rgba([90, 90, 90, 128]));
        alpha.put_pixel(0, 0, Rgba([90, 90, 90, 255]));
        let pdf_alpha = encode_rgba(&alpha).unwrap();
        let alpha_text = String::from_utf8_lossy(&pdf_alpha);
        assert!(alpha_text.contains("/ColorSpace /DeviceGray"));
        assert!(alpha_text.contains("/SMask 6 0 R"));
        assert!(alpha_text.contains("6 0 obj\n"));
    }

    #[test]
    fn encodes_jpeg_stream_and_scales_oversized_page_box() {
        let fake_jpg = [0xFF, 0xD8, 0xFF, 0xD9];
        let pdf = encode_jpeg_bytes(&fake_jpg, 28_800, 14_400, false);
        let text = String::from_utf8_lossy(&pdf);
        assert!(text.contains("/Filter /DCTDecode"));
        assert!(text.contains("/Width 28800 /Height 14400"));
        assert!(text.contains("/MediaBox [0 0 14400 7200]"));
    }
}
