//! Pure-Rust container handling: reading metadata and structure, and writing files back
//! without touching coded image data.

pub(crate) mod bmp;
pub(crate) mod gif;
pub(crate) mod heif;
pub(crate) mod jpeg;
pub(crate) mod jxl;
pub(crate) mod png;
pub(crate) mod riff;
pub(crate) mod tiff;

use lighter_plugin_sdk::CodecError;
use lighter_plugin_sdk::common::MetadataMode;

use crate::ImageFormat;

/// Note for an output whose source carried content credentials (Strip mode).
pub(crate) const CREDENTIALS_REMOVED: &str =
    "Content credentials (C2PA) were removed: their signature cannot survive recompression.";

/// Refuses Keep-mode jobs on files with content credentials: keeping them would leave a manifest
/// that no longer verifies, and dropping them would contradict Keep. Returns whether the file has
/// them (Strip mode removes them with the rest of the metadata).
pub(crate) fn check_content_credentials(
    format: ImageFormat,
    data: &[u8],
    mode: MetadataMode,
) -> Result<bool, CodecError> {
    let found = has_content_credentials(format, data);
    if found && mode == MetadataMode::Keep {
        return Err(CodecError::Unsupported(
            "the image carries signed content credentials (C2PA), which stop verifying once the file changes; \
             set Metadata to Strip to compress it without them"
                .into(),
        ));
    }
    Ok(found)
}

/// True when the file embeds a C2PA manifest (signed content credentials). Its signature covers
/// the file's exact bytes, so any re-encode or container rewrite leaves it unverifiable.
pub(crate) fn has_content_credentials(format: ImageFormat, data: &[u8]) -> bool {
    let has = |hay: &[u8], needle: &[u8]| hay.windows(needle.len()).any(|w| w == needle);
    match format {
        ImageFormat::Jpeg => jpeg::parse(data).is_ok_and(|info| {
            info.segments.iter().any(|s| s.marker == 0xEB && s.data.starts_with(b"JP") && has(s.data, b"c2pa"))
        }),
        ImageFormat::Png => png::chunks(data).is_ok_and(|c| c.iter().any(|c| &c.name == b"caBX")),
        ImageFormat::WebP => riff::chunks(data).is_ok_and(|c| c.iter().any(|c| &c.fourcc == b"C2PA")),
        ImageFormat::Jxl => jxl::has_jumbf(data),
        ImageFormat::Avif | ImageFormat::Heic => heif::has_c2pa_box(data),
        ImageFormat::Gif | ImageFormat::Tiff | ImageFormat::Bmp => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A JUMBF superbox whose description box is labelled `c2pa`.
    fn jumbf() -> Vec<u8> {
        let label =
            [&b"c2pa"[..], &[0x00, 0x11, 0x00, 0x10, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71], &[3], b"c2pa\0"]
                .concat();
        heif::make_box(b"jumb", &heif::make_box(b"jumd", &label))
    }

    #[test]
    fn content_credentials_are_found_in_every_container() {
        let app11 = [&b"JP"[..], &[0, 1, 0, 0, 0, 1], &jumbf()].concat();
        assert!(has_content_credentials(ImageFormat::Jpeg, &jpeg::tests::header(&[(0xEB, app11)])));
        assert!(!has_content_credentials(ImageFormat::Jpeg, &jpeg::tests::header(&[])));

        let mut png = png::SIGNATURE.to_vec();
        png::write_chunk(&mut png, b"IHDR", &[0; 13]);
        png::write_chunk(&mut png, b"caBX", &jumbf());
        png::write_chunk(&mut png, b"IEND", b"");
        assert!(has_content_credentials(ImageFormat::Png, &png));

        let chunk = [&b"C2PA"[..], &(jumbf().len() as u32).to_le_bytes(), &jumbf()].concat();
        let webp = [&b"RIFF"[..], &((4 + chunk.len()) as u32).to_le_bytes(), b"WEBP", &chunk].concat();
        assert!(has_content_credentials(ImageFormat::WebP, &webp));

        let jxl = [&[0, 0, 0, 0x0C, b'J', b'X', b'L', b' ', 0x0D, 0x0A, 0x87, 0x0A][..], &jumbf()].concat();
        assert!(has_content_credentials(ImageFormat::Jxl, &jxl));

        let avif = heif::build::single(b"avif", b"av01", vec![0; 8], Vec::new()).write();
        assert!(!has_content_credentials(ImageFormat::Avif, &avif));
        let uuid = heif::make_box(b"uuid", &[&heif::C2PA_UUID[..], &jumbf()].concat());
        assert!(has_content_credentials(ImageFormat::Avif, &[avif, uuid].concat()));
    }

    #[test]
    fn keep_mode_refuses_signed_files() {
        let mut png = png::SIGNATURE.to_vec();
        png::write_chunk(&mut png, b"IHDR", &[0; 13]);
        png::write_chunk(&mut png, b"caBX", &jumbf());
        png::write_chunk(&mut png, b"IEND", b"");
        assert!(matches!(
            check_content_credentials(ImageFormat::Png, &png, MetadataMode::Keep),
            Err(CodecError::Unsupported(_))
        ));
        assert!(check_content_credentials(ImageFormat::Png, &png, MetadataMode::Strip).unwrap());
    }
}
